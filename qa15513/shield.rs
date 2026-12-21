
#[cfg(test)]
#[test]
fn qa15513_x11_cover_and_capture_stay_separate() -> ResultType<()> {
    assert_eq!(env::var("RUNNER_ENVIRONMENT").unwrap(), "github-hosted");
    let (test, _) = RustConnection::connect(None)?;
    let root = test.setup().roots[0].root;
    let target = test.generate_id()?;
    test.create_window(0, target, root, 0, 0, 96, 96, 0, WindowClass::INPUT_OUTPUT, 0,
        &CreateWindowAux::new().background_pixel(0x214365u32))?.check()?;
    test.map_window(target)?.check()?;
    let grant = || Ok(super::ROOT_CAPTURE.try_acquire_many(super::ROOT_READERS)?);
    let mut cover = Screen::open(&|| Ok(()), grant)?;
    assert!(super::try_root_capture().is_none());
    let local = || -> ResultType<Vec<u8>> {
        let pixel = test.get_image(ImageFormat::Z_PIXMAP, root, 20, 20, 1, 1, u32::MAX)?.reply()?;
        Ok(pixel.data[..3].to_vec())
    };
    assert_eq!(local()?, [0x21, 0x18, 0x12]);
    assert_eq!(cover.frame((20, 20), 1, 1)?, [0x65, 0x43, 0x21, 255]);
    let (w, h) = cover.size();
    let image = [0x33, 0x88, 0xbb, 0xff].repeat(w * h);
    cover.cover(&image, w, h)?;
    assert_eq!(local()?, [0x33, 0x88, 0xbb]);
    assert!(cover.cover(&image[..16], w, h).is_err());
    assert_eq!(local()?, [0x33, 0x88, 0xbb]);
    test.change_window_attributes(target, &ChangeWindowAttributesAux::new().background_pixel(0x113355u32))?.check()?;
    test.clear_area(false, target, 0, 0, 0, 0)?.check()?;
    assert_eq!(cover.frame((20, 20), 1, 1)?, [0x55, 0x33, 0x11, 255]);
    assert_eq!(local()?, [0x33, 0x88, 0xbb]);
    cover.cover(&[], 0, 0)?;
    assert_eq!(local()?, [0x21, 0x18, 0x12]);
    cover.check()?;
    assert!(Screen::open(&|| Ok(()), grant).is_err());
    drop(cover);
    assert!(super::try_root_capture().is_some());
    let count = std::cell::Cell::new(0);
    let cancel = || {
        count.set(count.get() + 1);
        ensure!(count.get() < 2, "revoked before redirect");
        Ok(())
    };
    assert!(Screen::open(&cancel, grant).is_err());
    assert_eq!(count.get(), 2);
    let mut fresh = Screen::open(&|| Ok(()), grant)?;
    fresh.check()?;
    println!("X11: built-in -> custom -> invalid kept previous -> reset; capture changed without exposing the window; cancelled then reopened");
    Ok(())
}

#[cfg(test)]
#[test]
fn qa15513_x11_input_cancels_and_releases_virtual_devices() -> ResultType<()> {
    assert_eq!(env::var("RUNNER_ENVIRONMENT").unwrap(), "github-hosted");
    let _keep_server = RustConnection::connect(None)?;
    let open = super::input::Input::open_on;
    let count = std::cell::Cell::new(0);
    assert!(open(None, &|| {
        count.set(count.get() + 1);
        ensure!(count.get() < 2, "cancelled on second device");
        Ok(())
    }).is_err());
    assert_eq!(count.get(), 2);
    for _ in 0..3 {
        let mut input = open(None, &|| Ok(()))?;
        assert!(!input.check()?);
        drop(input);
    }
    println!("XInput: cancelled after first virtual device, acquired and released three times");
    Ok(())
}
