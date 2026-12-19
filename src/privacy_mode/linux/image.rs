use crate::privacy_mode::screen_image::valid_image;
use hbb_common::{
    anyhow::{anyhow, ensure},
    libc::{O_NOFOLLOW, O_PATH},
    users::{get_effective_uid, get_user_by_uid, os::unix::UserExt},
    ResultType,
};
use image::{codecs::jpeg::JpegDecoder, DynamicImage, ImageDecoder};
use std::{
    fs::File,
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};
use tiny_skia::{Color, FilterQuality, PixmapMut, PixmapPaint, PixmapRef, Transform};

const MAX_JPEG: usize = 4 * 1024 * 1024;

pub(super) fn render(fit: u8, jpeg: &[u8], size: (usize, usize)) -> ResultType<Vec<u8>> {
    let (width, height) = size;
    ensure!(
        (1..=i16::MAX as usize).contains(&width)
            && (1..=i16::MAX as usize).contains(&height)
            && width * height <= 8192 * 4320,
        "Unsupported privacy screen dimensions"
    );
    ensure!(jpeg.len() <= MAX_JPEG, "Privacy screen JPEG too large");
    let mut data = Vec::with_capacity(1 + jpeg.len());
    data.push(fit);
    data.extend_from_slice(jpeg);
    ensure!(valid_image(&data), "Invalid privacy screen JPEG");
    drop(data);

    let mut decoder = JpegDecoder::new(jpeg)?;
    let (iw, ih) = decoder.dimensions();
    let (w, h) = (width as f32, height as f32);
    let (sx, sy) = (w / iw as f32, h / ih as f32);
    let (dw, dh) = match fit {
        0 => (iw as f32 * sx.max(sy), ih as f32 * sx.max(sy)),
        1 => (iw as f32 * sx.min(sy), ih as f32 * sx.min(sy)),
        _ => (w, h),
    };
    if dw < iw as f32 && dh < ih as f32 {
        decoder.scale(dw.ceil() as u16, dh.ceil() as u16)?;
    }
    let pixels = DynamicImage::from_decoder(decoder)?.into_rgba8();
    let source = PixmapRef::from_bytes(&pixels, pixels.width(), pixels.height())
        .ok_or_else(|| anyhow!("Invalid privacy screen pixels"))?;
    // Clip cover directly to the display. Resizing to the full cover rectangle
    // first could allocate a huge intermediate for a very thin JPEG.
    let transform = Transform::from_row(
        dw / pixels.width() as f32,
        0.,
        0.,
        dh / pixels.height() as f32,
        (w - dw) / 2.,
        (h - dh) / 2.,
    );
    let mut bgra = Vec::new();
    bgra.try_reserve_exact(width * height * 4)?;
    bgra.resize(width * height * 4, 0);
    let mut target = PixmapMut::from_bytes(&mut bgra, width as u32, height as u32)
        .ok_or_else(|| anyhow!("Invalid privacy screen target"))?;
    target.fill(Color::BLACK);
    let paint = PixmapPaint {
        quality: FilterQuality::Bilinear,
        ..Default::default()
    };
    target.draw_pixmap(0, 0, source, &paint, transform, None);
    for pixel in bgra.chunks_exact_mut(4) {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
    Ok(bgra)
}

pub(super) fn local() -> ResultType<Option<(u8, Vec<u8>)>> {
    let uid = crate::platform::get_active_userid_fresh().parse::<u32>()?;
    ensure!(uid != 0 && uid == get_effective_uid(), "Missing desktop user");
    let user = get_user_by_uid(uid).ok_or_else(|| anyhow!("Unknown desktop user"))?;
    let home = user.home_dir();
    ensure!(home.is_absolute(), "Invalid desktop home");
    let mut data = match read_local(home, uid) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    ensure!(valid_image(&data), "Invalid local privacy screen JPEG");
    Ok(Some((data.remove(0), data)))
}

fn read_local(home: &Path, uid: u32) -> io::Result<Vec<u8>> {
    // A service may be privileged. Pin each component without following links
    // and do not open the final inode for reading until it is a regular file.
    let pin = |path: &Path| {
        File::options()
            .read(true)
            .custom_flags(O_PATH | O_NOFOLLOW)
            .open(path)
    };
    let pinned = |file: &File| PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
    let mut dir = pin(home)?;
    for name in [".local", "share", "RustDesk", "privacy-screen.bin"] {
        let meta = dir.metadata()?;
        if !meta.is_dir() || meta.uid() != uid {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        dir = pin(&pinned(&dir).join(name))?;
    }
    let meta = dir.metadata()?;
    if !meta.is_file() || meta.uid() != uid || meta.nlink() != 1 || meta.mode() & 0o022 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if !(2..=1 + MAX_JPEG as u64).contains(&meta.len()) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut file = File::open(pinned(&dir))?;
    let mut data = vec![0; meta.len() as usize];
    file.read_exact(&mut data)?;
    if file.read(&mut [0])? != 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{codecs::jpeg::JpegEncoder, ColorType};

    fn stripes() -> Vec<u8> {
        let mut jpeg = Vec::new();
        let row = [
            [255, 0, 0].repeat(8),
            [0, 255, 0].repeat(8),
            [0, 0, 255].repeat(8),
        ]
        .concat();
        JpegEncoder::new(&mut jpeg)
            .encode(&row.repeat(8), 24, 8, ColorType::Rgb8)
            .unwrap();
        jpeg
    }

    #[test]
    fn cover_crops_contain_letterboxes_and_stretch_fills_in_bgra() {
        let jpeg = stripes();
        let draw = |fit| {
            let pixels = render(fit, &jpeg, (24, 24)).unwrap();
            assert_eq!(pixels.len(), 24 * 24 * 4);
            assert!(pixels.chunks_exact(4).all(|p| p[3] == 255));
            pixels
        };
        let cover = draw(0);
        assert!(cover[4 * 3 + 1] > 240 && cover[4 * 20 + 1] > 240);
        let contain = draw(1);
        assert_eq!(&contain[..4], &[0, 0, 0, 255]);
        assert!(contain[4 * (12 * 24 + 3) + 2] > 240);
        let stretch = draw(2);
        assert!(stretch[4 * 3 + 2] > 240 && stretch[4 * 20] > 240);
        let thumbnail = render(2, &jpeg, (3, 1)).unwrap();
        assert!(thumbnail[2] > 240 && thumbnail[5] > 240 && thumbnail[8] > 240);
    }

    #[test]
    fn rejects_invalid_inputs_before_allocating_the_display() {
        let mut jpeg = stripes();
        assert!(render(3, &jpeg, (1, 1)).is_err());
        assert!(render(0, &jpeg, (usize::MAX, usize::MAX)).is_err());
        assert!(render(0, &jpeg, (0, 1)).is_err());
        let frame = jpeg.windows(2).position(|v| v == [0xff, 0xc0]).unwrap();
        jpeg[frame + 1] = 0xc2;
        assert!(render(0, &jpeg, (1, 1)).is_err());
    }

    #[test]
    fn reads_only_bounded_owned_files_without_symlinks() {
        use std::{
            fs,
            os::unix::fs::{symlink, PermissionsExt},
        };
        let home = std::env::temp_dir().join(hbb_common::uuid::Uuid::new_v4().to_string());
        fs::create_dir(&home).unwrap();
        let uid = home.metadata().unwrap().uid();
        let app = home.join(".local/share/RustDesk");
        fs::create_dir_all(&app).unwrap();
        let path = app.join("privacy-screen.bin");
        assert_eq!(
            read_local(&home, uid).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        fs::create_dir(&path).unwrap();
        assert!(read_local(&home, uid).is_err());
        fs::remove_dir(&path).unwrap();
        let mut data = vec![1];
        data.extend(stripes());
        fs::write(&path, &data).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_local(&home, uid).unwrap(), data);
        assert!(read_local(&home, uid.wrapping_add(1)).is_err());
        fs::hard_link(&path, app.join("link")).unwrap();
        assert!(read_local(&home, uid).is_err());
        fs::remove_file(app.join("link")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();
        assert!(read_local(&home, uid).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::rename(&path, app.join("real")).unwrap();
        symlink("real", &path).unwrap();
        assert!(read_local(&home, uid).is_err());
        fs::remove_file(&path).unwrap();
        File::create(&path)
            .unwrap()
            .set_len(MAX_JPEG as u64 + 2)
            .unwrap();
        assert!(read_local(&home, uid).is_err());
        fs::remove_dir_all(home).unwrap();
    }
}
