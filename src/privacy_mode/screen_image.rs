use base::message_proto::PrivacyScreenImage;

const MAX_CHUNK: usize = 64 * 1024;
const MAX_PAYLOAD: usize = 1 + 4 * 1024 * 1024;

// Match the normalized single-scan format in res/privacy_screen/privacy_screen.h
// before handing untrusted bytes to a platform decoder.
pub(crate) fn valid_image(data: &[u8]) -> bool {
    let [0..=2, 0xff, 0xd8, jpeg @ .., 0xff, 0xd9] = data else {
        return false;
    };
    if data.len() > MAX_PAYLOAD {
        return false;
    }
    let mut jpeg = jpeg;
    let mut components: &[u8] = &[];
    let mut quantization = [false; 4];
    let mut huffman = [[false; 2]; 2];
    while let [0xff, marker, hi, lo, rest @ ..] = jpeg {
        let length = u16::from_be_bytes([*hi, *lo]) as usize;
        if length < 2 || length - 2 > rest.len() {
            return false;
        }
        let (segment, tail) = rest.split_at(length - 2);
        jpeg = tail;
        match marker {
            0xc0 => {
                let [8, h1, h2, w1, w2, count @ (1 | 3), frame @ ..] = segment else {
                    return false;
                };
                if !components.is_empty()
                    || !(1..=4096).contains(&u16::from_be_bytes([*h1, *h2]))
                    || !(1..=4096).contains(&u16::from_be_bytes([*w1, *w2]))
                    || frame.len() != 3 * *count as usize
                    || frame
                        .chunks_exact(3)
                        .any(|c| !(1..=4).contains(&(c[1] >> 4)) || !(1..=4).contains(&(c[1] & 15)))
                {
                    return false;
                }
                components = frame;
            }
            0xda => {
                let channels = components.len() / 3;
                if channels == 0
                    || segment.len() != 4 + 2 * channels
                    || segment[0] as usize != channels
                    || !segment.ends_with(&[0, 63, 0])
                    || jpeg.is_empty()
                {
                    return false;
                }
                for (frame, scan) in components.chunks_exact(3).zip(segment[1..].chunks_exact(2)) {
                    let tables = scan[1] as usize;
                    if frame[0] != scan[0]
                        || quantization.get(frame[2] as usize) != Some(&true)
                        || huffman[0].get(tables >> 4) != Some(&true)
                        || huffman[1].get(tables & 15) != Some(&true)
                    {
                        return false;
                    }
                }
                // Only stuffed bytes and restart markers may precede the final EOI.
                let mut scan = jpeg.iter();
                while let Some(byte) = scan.next() {
                    if *byte == 0xff && !matches!(scan.next(), Some(0 | 0xd0..=0xd7)) {
                        return false;
                    }
                }
                return true;
            }
            0xdb if !segment.is_empty() && segment.len() % 65 == 0 => {
                for table in segment.chunks_exact(65) {
                    if table[0] > 3 || table[1..].contains(&0) {
                        return false;
                    }
                    quantization[table[0] as usize] = true;
                }
            }
            0xc4 if !segment.is_empty() => {
                let mut tables = segment;
                while !tables.is_empty() {
                    if tables.len() < 17 || !matches!(tables[0], 0 | 1 | 0x10 | 0x11) {
                        return false;
                    }
                    let count: usize = tables[1..17].iter().map(|&n| n as usize).sum();
                    if !(1..=256).contains(&count) || tables.len() < 17 + count {
                        return false;
                    }
                    let id = tables[0] as usize;
                    huffman[id >> 4][id & 15] = true;
                    tables = &tables[17 + count..];
                }
            }
            0xdd if segment.len() == 2 => {}
            0xe0 => {}
            _ => return false,
        }
    }
    false
}

#[derive(Default)]
pub(crate) struct Upload {
    id: Option<u64>,
    data: Vec<u8>,
}

impl Upload {
    #[cfg(any(feature = "flutter", test))]
    pub(crate) fn receive_preview(
        &mut self,
        chunk: &PrivacyScreenImage,
    ) -> Result<Option<Vec<u8>>, &'static str> {
        if chunk.reset || (!chunk.last && self.data.len() + chunk.data.len() >= MAX_PAYLOAD) {
            return Err("Invalid privacy screen preview");
        }
        let image = self.receive(chunk, true)?;
        if image.as_ref().is_some_and(|data| !valid_image(data)) {
            return Err("Invalid privacy screen preview");
        }
        Ok(image)
    }

    pub(crate) fn receive(
        &mut self,
        chunk: &PrivacyScreenImage,
        permitted: bool,
    ) -> Result<Option<Vec<u8>>, &'static str> {
        // Keep only the finished id so trailing chunks cannot cause extra replies.
        let same_id = self.id.replace(chunk.id) == Some(chunk.id);
        let mut data = std::mem::take(&mut self.data);
        if same_id && data.is_empty() {
            return Ok(None);
        }
        if !permitted {
            return Err("Privacy screen image not allowed");
        }
        if chunk.id == 0 || !chunk.error.is_empty() {
            return Err("Invalid privacy screen image request");
        }
        if !same_id {
            data.clear();
        }
        if chunk.offset as usize != data.len() {
            return Err("Invalid privacy screen image offset");
        }
        if chunk.reset {
            if chunk.last && chunk.offset == 0 && chunk.data.is_empty() {
                return Ok(Some(vec![255]));
            }
            return Err("Invalid privacy screen image reset");
        }
        if chunk.data.is_empty()
            || chunk.data.len() > MAX_CHUNK
            || data.len() + chunk.data.len() > MAX_PAYLOAD
            || (data.is_empty() && chunk.data[0] > 2)
        {
            return Err("Invalid privacy screen image chunk");
        }
        data.extend_from_slice(&chunk.data);
        if !chunk.last {
            self.data = data;
            return Ok(None);
        }
        // The renderer validates and decodes the JPEG before replacing any image.
        if !data[1..].starts_with(&[0xff, 0xd8, 0xff]) || !data.ends_with(&[0xff, 0xd9]) {
            return Err("Invalid privacy screen JPEG");
        }
        Ok(Some(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn preview_accepts_only_a_complete_bounded_baseline_image() {
        let mut data = vec![2];
        image::codecs::jpeg::JpegEncoder::new(&mut data)
            .encode(&[10, 20, 30], 1, 1, image::ColorType::Rgb8)
            .unwrap();
        let mut preview = Upload::default();
        let mut chunk = PrivacyScreenImage {
            id: 7,
            reply: true,
            data: data[..5].to_vec().into(),
            ..Default::default()
        };
        assert_eq!(preview.receive_preview(&chunk), Ok(None));
        chunk.offset = 5;
        chunk.last = true;
        chunk.data = data[5..].to_vec().into();
        assert_eq!(preview.receive_preview(&chunk), Ok(Some(data.clone())));

        let frame = data.windows(2).position(|v| v == [0xff, 0xc0]).unwrap();
        for (index, value) in [
            (0, 3),
            (frame + 1, 0xc2),
            (frame + 5, 16),
            (frame + 8, 0),
            (frame + 11, 0),
            (frame + 12, 4),
        ] {
            let mut invalid = data.clone();
            invalid[index] = value;
            assert!(!valid_image(&invalid));
        }
        data.extend_from_slice(&[0xff, 0xd9]);
        assert!(!valid_image(&data));
    }

    #[test]
    fn preview_rejects_upload_resets_and_incomplete_frames() {
        let mut chunk = PrivacyScreenImage {
            id: 7,
            reply: true,
            last: true,
            reset: true,
            ..Default::default()
        };
        assert!(Upload::default().receive_preview(&chunk).is_err());
        chunk.reset = false;
        chunk.data = vec![0, 0xff, 0xd8, 0xff, 0xc0, 0, 17, 8, 0xff, 0xd9].into();
        assert!(Upload::default().receive_preview(&chunk).is_err());
    }

    #[test]
    fn commits_only_complete_images_and_explicit_resets() {
        let mut upload = Upload::default();
        let mut chunk = PrivacyScreenImage {
            id: 1,
            data: vec![2, 0xff, 0xd8].into(),
            ..Default::default()
        };
        assert_eq!(upload.receive(&chunk, true), Ok(None));
        chunk.offset = 3;
        chunk.data = vec![0xff, 0xe0, 0xff, 0xd9].into();
        chunk.last = true;
        assert_eq!(
            upload.receive(&chunk, true),
            Ok(Some(vec![2, 0xff, 0xd8, 0xff, 0xe0, 0xff, 0xd9]))
        );
        assert_eq!(upload.receive(&chunk, true), Ok(None));
        chunk.id = 2;
        chunk.reset = true;
        chunk.offset = 0;
        assert!(upload.receive(&chunk, true).is_err());
        chunk.id = 3;
        chunk.data = Default::default();
        assert_eq!(upload.receive(&chunk, true), Ok(Some(vec![255])));
    }

    #[test]
    fn rejects_wrong_id_order_and_revoked_permission_without_resuming() {
        for (id, offset, permitted) in [(2, 3, true), (1, 4, true), (1, 3, false)] {
            let mut upload = Upload::default();
            let mut chunk = PrivacyScreenImage {
                id: 1,
                data: vec![0, 0xff, 0xd8].into(),
                ..Default::default()
            };
            assert_eq!(upload.receive(&chunk, true), Ok(None));
            chunk.id = id;
            chunk.offset = offset;
            chunk.data = vec![0xff, 0xe0, 0xff, 0xd9].into();
            chunk.last = true;
            assert!(upload.receive(&chunk, permitted).is_err());
            chunk.id = 1;
            chunk.offset = 3;
            assert!(!matches!(upload.receive(&chunk, true), Ok(Some(_))));
        }
    }

    #[test]
    fn bounds_each_chunk_and_the_whole_image() {
        let mut upload = Upload::default();
        let mut chunk = PrivacyScreenImage {
            id: 1,
            data: vec![0; MAX_CHUNK + 1].into(),
            ..Default::default()
        };
        assert!(upload.receive(&chunk, true).is_err());
        chunk.id = 2;
        chunk.data = vec![0; MAX_CHUNK].into();
        for _ in 0..64 {
            assert_eq!(upload.receive(&chunk, true), Ok(None));
            chunk.offset += MAX_CHUNK as u32;
        }
        chunk.data = vec![0, 0].into();
        assert!(upload.receive(&chunk, true).is_err());
    }
}
