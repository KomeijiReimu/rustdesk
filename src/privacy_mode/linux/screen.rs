//! Exclusive X11 compositor. Only the cover ever goes to the overlay; the
//! desktop is composed into a separate pixmap that never backs a window.
use hbb_common::{
    anyhow::{anyhow, ensure},
    bail, ResultType,
};
use std::{collections::HashMap, env};
use x11rb::{
    connection::Connection,
    errors::ReplyError,
    protocol::{composite, damage, randr, render, shape, xfixes, xproto::*, ErrorKind, Event},
    rust_connection::RustConnection,
    CURRENT_TIME, NONE,
};

// Closing this dedicated connection also releases the grab, cursor hide,
// selection and any remaining resources if the server stops responding.
pub(super) struct Screen {
    conn: RustConnection,
    root: Window,
    bounds: Rectangle,
    selection: Atom,
    owner: Window,
    overlay: Window,
    notice: Pixmap,
    hint: Rectangle,
    gc: Gcontext,
    desktop: Pixmap,
    picture: render::Picture,
    formats: HashMap<Visualid, render::Pictformat>,
    damage: damage::Damage,
    changes: xfixes::Region,
    // Keep root capture excluded until after the overlay connection is gone.
    _permit: super::Root,
}

impl Drop for Screen {
    fn drop(&mut self) {
        // Restore normal painting under the shield, then wait for the server
        // to remove it before the caller can resume ordinary root capture.
        if let Err(error) = self.remove_overlay() {
            hbb_common::log::trace!("Cannot remove X11 privacy overlay: {error}");
        }
    }
}

fn connect(display: &str) -> ResultType<RustConnection> {
    let (host, number) = display
        .split_once(':')
        .ok_or_else(|| anyhow!("Missing X display"))?;
    ensure!(
        matches!(host, "" | "unix" | "unix/"),
        "Privacy requires a local native X11 session"
    );
    let number = number.strip_suffix(".0").unwrap_or(number).parse::<u16>()?;
    let (conn, _) = RustConnection::connect(Some(&format!("unix/:{number}")))?;
    ensure!(
        conn.setup().roots.len() == 1 && !conn.query_extension(b"XWAYLAND")?.reply()?.present,
        "Unsupported X11 screen or Xwayland"
    );
    let version = composite::query_version(&conn, 0, 4)?.reply()?;
    ensure!(
        (version.major_version, version.minor_version) >= (0, 3),
        "X Composite 0.3 required"
    );
    ensure!(
        xfixes::query_version(&conn, 5, 0)?.reply()?.major_version >= 4,
        "XFixes 4 required"
    );
    let version = shape::query_version(&conn)?.reply()?;
    ensure!(
        (version.major_version, version.minor_version) >= (1, 1),
        "X Shape 1.1 required"
    );
    render::query_version(&conn, 0, 11)?.reply()?;
    damage::query_version(&conn, 1, 1)?.reply()?;
    let version = randr::query_version(&conn, 1, 3)?.reply()?;
    ensure!(
        (version.major_version, version.minor_version) >= (1, 3),
        "RandR 1.3 required"
    );
    let root = conn.setup().roots[0].root;
    randr::select_input(
        &conn,
        root,
        randr::NotifyMask::SCREEN_CHANGE
            | randr::NotifyMask::CRTC_CHANGE
            | randr::NotifyMask::OUTPUT_CHANGE,
    )?
    .check()?;
    let resources = randr::get_screen_resources_current(&conn, root)?.reply()?;
    let mut active = false;
    for output in resources.outputs {
        let info = randr::get_output_info(&conn, output, resources.config_timestamp)?.reply()?;
        ensure!(
            info.status == randr::SetConfig::SUCCESS && !info.name.starts_with(b"XWAYLAND"),
            "Unsupported X11 output or Xwayland"
        );
        active |= info.crtc != NONE;
    }
    ensure!(active, "No active X11 outputs");
    Ok(conn)
}

fn formats(conn: &RustConnection) -> ResultType<HashMap<Visualid, render::Pictformat>> {
    let setup = conn.setup();
    let screen = &setup.roots[0];
    ensure!(
        screen.root_depth == 24
            && setup.image_byte_order == ImageOrder::LSB_FIRST
            && setup
                .pixmap_formats
                .iter()
                .any(|f| f.depth == 24 && f.bits_per_pixel == 32 && f.scanline_pad == 32),
        "Unsupported X11 image layout"
    );
    let reply = render::query_pict_formats(conn)?.reply()?;
    let render_screen = reply
        .screens
        .first()
        .ok_or_else(|| anyhow!("No XRender screen"))?;
    let mut formats = HashMap::new();
    for depth in &render_screen.depths {
        for visual in &depth.visuals {
            if reply.formats.iter().any(|f| {
                let d = f.direct;
                f.id == visual.format
                    && f.type_ == render::PictType::DIRECT
                    && (d.red_shift, d.green_shift, d.blue_shift) == (16, 8, 0)
                    && (d.red_mask, d.green_mask, d.blue_mask) == (255, 255, 255)
                    && ((f.depth == 24 && d.alpha_mask == 0)
                        || (f.depth == 32 && d.alpha_shift == 24 && d.alpha_mask == 255))
            }) {
                formats.insert(visual.visual, visual.format);
            }
        }
    }
    for visual in screen.allowed_depths.iter().flat_map(|d| &d.visuals) {
        if visual.class != VisualClass::TRUE_COLOR {
            formats.remove(&visual.visual_id);
        }
    }
    ensure!(
        formats.contains_key(&screen.root_visual),
        "Unsupported X11 root visual"
    );
    Ok(formats)
}

fn notice(
    conn: &RustConnection,
    pixmap: Pixmap,
    gc: Gcontext,
    bounds: Rectangle,
) -> ResultType<Rectangle> {
    let font = conn.generate_id()?;
    conn.open_font(font, b"fixed")?.check()?;
    let dark = 0x121821;
    conn.create_gc(
        gc,
        pixmap,
        &CreateGCAux::new()
            .graphics_exposures(0)
            .foreground(dark)
            .background(dark)
            .font(font),
    )?
    .check()?;
    conn.poly_fill_rectangle(pixmap, gc, &[bounds])?.check()?;
    conn.change_gc(gc, &ChangeGCAux::new().foreground(0xffffff))?
        .check()?;
    let (mut left, mut top, mut bottom) = (bounds.width as i16 / 2, bounds.height as i16, 0);
    for (text, offset) in [
        (b"RustDesk privacy mode".as_slice(), -5),
        (b"Ctrl+Shift+P to exit", 15),
    ] {
        let chars: Vec<_> = text
            .iter()
            .map(|&byte2| Char2b { byte1: 0, byte2 })
            .collect();
        let extents = conn.query_text_extents(font, &chars)?.reply()?;
        let x = (i32::from(bounds.width) - extents.overall_width) / 2;
        let y = (bounds.height / 2) as i16 + offset;
        ensure!(
            x >= 0
                && y >= extents.font_ascent
                && i32::from(y) + i32::from(extents.font_descent) <= i32::from(bounds.height),
            "X11 screen too small for privacy notice"
        );
        conn.image_text8(pixmap, gc, x as i16, y, text)?.check()?;
        left = left.min((x as i16 - 6).max(0));
        top = top.min((y - extents.font_ascent - 2).max(0));
        bottom = bottom.max((y + extents.font_descent + 2).min(bounds.height as i16));
    }
    conn.close_font(font)?.check()?;
    conn.change_gc(gc, &ChangeGCAux::new().foreground(0))?
        .check()?;
    Ok(Rectangle {
        x: left,
        y: top,
        width: bounds.width - 2 * left as u16,
        height: (bottom - top) as u16,
    })
}

impl Screen {
    fn remove_overlay(&self) -> ResultType<()> {
        let unredirect =
            composite::unredirect_subwindows(&self.conn, self.root, composite::Redirect::MANUAL)?
                .check();
        composite::release_overlay_window(&self.conn, self.root)?.check()?;
        unredirect?;
        Ok(())
    }

    pub(super) fn open(
        check: &dyn Fn() -> ResultType<()>,
        acquire: impl FnOnce() -> ResultType<super::Root>,
    ) -> ResultType<Self> {
        ensure!(
            env::var_os("WAYLAND_DISPLAY").is_none()
                && env::var("XDG_SESSION_TYPE").map_or(true, |s| s == "x11"),
            "Privacy requires a local native X11 session"
        );
        Self::install(connect(&env::var("DISPLAY")?)?, true, check, acquire)
    }

    pub(super) fn shield(
        guest: &super::guest::Guest,
        check: &dyn Fn() -> ResultType<()>,
        acquire: impl FnOnce() -> ResultType<super::Root>,
    ) -> ResultType<(Self, i32)> {
        let conn = connect(&guest.parent)?;
        let pid = super::guest::xorg_pid(&conn)?;
        guest.check_window(&conn)?;
        Ok((Self::install(conn, false, check, acquire)?, pid))
    }

    pub(super) fn check_guest(&self, guest: &super::guest::Guest) -> ResultType<()> {
        guest.check_window(&self.conn)
    }

    fn install(
        conn: RustConnection,
        capture: bool,
        check: &dyn Fn() -> ResultType<()>,
        acquire: impl FnOnce() -> ResultType<super::Root>,
    ) -> ResultType<Self> {
        // A partially installed connection must drop before the permit too.
        let permit;
        let conn = conn;
        let screen = &conn.setup().roots[0];
        let root = screen.root;
        let selection = conn.intern_atom(false, b"_NET_WM_CM_S0")?.reply()?.atom;
        ensure!(
            conn.get_selection_owner(selection)?.reply()?.owner == NONE,
            "X11 compositor already active"
        );
        let formats = formats(&conn)?;
        let (width, height) = (screen.width_in_pixels, screen.height_in_pixels);
        ensure!(
            width <= i16::MAX as u16
                && height <= i16::MAX as u16
                && usize::from(width) * usize::from(height) <= 8192 * 4320,
            "Unsupported X11 dimensions"
        );
        let bounds = Rectangle {
            x: 0,
            y: 0,
            width,
            height,
        };
        let owner = conn.generate_id()?;
        conn.create_window(
            0,
            owner,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new(),
        )?
        .check()?;
        let desktop = conn.generate_id()?;
        let picture = conn.generate_id()?;
        let gc = conn.generate_id()?;
        let cover = conn.generate_id()?;
        let damage = conn.generate_id()?;
        let changes = conn.generate_id()?;
        for pixmap in [desktop, cover] {
            conn.create_pixmap(24, pixmap, root, width, height)?
                .check()?;
        }
        render::create_picture(
            &conn,
            picture,
            desktop,
            formats[&screen.root_visual],
            &Default::default(),
        )?
        .check()?;
        let hint = notice(&conn, cover, gc, bounds)?;
        xfixes::create_region(&conn, changes, &[])?.check()?;

        // Only the ownership check and shield installation need exclusivity.
        // No client enumeration, image upload or user callbacks under the grab.
        permit = acquire()?;
        check()?;
        conn.grab_server()?.check()?;
        ensure!(
            conn.get_selection_owner(selection)?.reply()?.owner == NONE,
            "X11 compositor already active"
        );
        check()?;
        composite::redirect_subwindows(&conn, root, composite::Redirect::MANUAL)?.check()?;
        conn.set_selection_owner(owner, selection, CURRENT_TIME)?
            .check()?;
        let overlay = composite::get_overlay_window(&conn, root)?
            .reply()?
            .overlay_win;
        // Arm cleanup immediately, including failures while still grabbed.
        let mut this = Self {
            conn,
            root,
            bounds,
            selection,
            owner,
            overlay,
            notice: cover,
            hint,
            gc,
            desktop,
            picture,
            formats,
            damage,
            changes,
            _permit: permit,
        };
        let conn = &this.conn;
        xfixes::set_window_shape_region(conn, overlay, shape::SK::INPUT, 0, 0, changes)?.check()?;
        xfixes::hide_cursor(conn, root)?.check()?;
        let events = EventMask::STRUCTURE_NOTIFY
            | EventMask::SUBSTRUCTURE_NOTIFY
            | EventMask::VISIBILITY_CHANGE;
        conn.change_window_attributes(
            overlay,
            &ChangeWindowAttributesAux::new()
                .background_pixmap(cover)
                .event_mask(events),
        )?
        .check()?;
        conn.clear_area(false, overlay, 0, 0, 0, 0)?.check()?;
        shape::select_input(conn, overlay, true)?.check()?;
        damage::create(conn, damage, overlay, damage::ReportLevel::NON_EMPTY)?.check()?;
        damage::subtract(conn, damage, NONE, NONE)?.check()?;
        conn.ungrab_server()?.check()?;
        this.check()?;
        if capture {
            this.frame((0, 0), width.into(), height.into())?;
            this.check()?;
        }
        Ok(this)
    }

    pub(super) fn size(&self) -> (usize, usize) {
        (self.bounds.width.into(), self.bounds.height.into())
    }

    pub(super) fn check(&mut self) -> ResultType<()> {
        let c = &self.conn;
        ensure!(
            c.get_selection_owner(self.selection)?.reply()?.owner == self.owner,
            "Lost X11 compositor ownership"
        );
        let attrs = c.get_window_attributes(self.overlay)?.reply()?;
        ensure!(
            attrs.map_state == MapState::VIEWABLE
                && attrs.visual == c.setup().roots[0].root_visual
                && c.query_tree(self.overlay)?.reply()?.children.is_empty(),
            "X11 privacy overlay changed"
        );
        for window in [self.root, self.overlay] {
            let g = c.get_geometry(window)?.reply()?;
            ensure!(
                (g.x, g.y, g.border_width) == (0, 0, 0)
                    && (g.width as usize, g.height as usize) == self.size(),
                "X11 screen geometry changed"
            );
        }
        let shape = shape::query_extents(c, self.overlay)?.reply()?;
        ensure!(
            !shape.bounding_shaped
                && !shape.clip_shaped
                && shape::get_rectangles(c, self.overlay, shape::SK::INPUT)?
                    .reply()?
                    .rectangles
                    .is_empty(),
            "X11 privacy overlay shape changed"
        );
        damage::subtract(c, self.damage, NONE, self.changes)?.check()?;
        ensure!(
            xfixes::fetch_region(c, self.changes)?
                .reply()?
                .rectangles
                .is_empty(),
            "Unexpected drawing on X11 privacy overlay"
        );
        while let Some(event) = c.poll_for_event()? {
            match event {
                Event::DamageNotify(_) | Event::MappingNotify(_) => (),
                Event::Error(e) => bail!("X11 privacy protocol error: {e:?}"),
                Event::RandrNotify(_) | Event::RandrScreenChangeNotify(_) => {
                    bail!("X11 display topology changed")
                }
                _ => bail!("Unexpected X11 privacy overlay event: {event:?}"),
            }
        }
        Ok(())
    }

    pub(super) fn cover(&mut self, bgra: &[u8], width: usize, height: usize) -> ResultType<()> {
        ensure!(
            bgra.is_empty() || ((width, height) == self.size() && bgra.len() == width * height * 4),
            "Invalid X11 cover dimensions"
        );
        self.check()?;
        let c = &self.conn;
        let mut pixmap = self.notice;
        if !bgra.is_empty() {
            let stride = width * 4;
            let rows =
                (usize::from(c.setup().maximum_request_length) * 4).saturating_sub(24) / stride;
            ensure!(rows > 0, "X11 cover row exceeds request limit");
            pixmap = c.generate_id()?;
            c.create_pixmap(24, pixmap, self.root, width as u16, height as u16)?
                .check()?;
            for (i, chunk) in bgra.chunks(rows * stride).enumerate() {
                c.put_image(
                    ImageFormat::Z_PIXMAP,
                    pixmap,
                    self.gc,
                    width as u16,
                    (chunk.len() / stride) as u16,
                    0,
                    (i * rows) as i16,
                    0,
                    24,
                    chunk,
                )?
                .check()?;
            }
            // Copy both trusted lines and their opaque backdrop last. The
            // shared GC keeps its black foreground for subsequent frames.
            let hint = self.hint;
            c.copy_area(
                self.notice,
                pixmap,
                self.gc,
                hint.x,
                hint.y,
                hint.x,
                self.bounds.height.saturating_sub(hint.height + 6) as i16,
                hint.width,
                hint.height,
            )?
            .check()?;
        }
        // The window holds a reference to the complete pixmap across exposures.
        c.change_window_attributes(
            self.overlay,
            &ChangeWindowAttributesAux::new().background_pixmap(pixmap),
        )?
        .check()?;
        c.clear_area(false, self.overlay, 0, 0, 0, 0)?.check()?;
        if pixmap != self.notice {
            c.free_pixmap(pixmap)?.check()?;
        }
        damage::subtract(c, self.damage, NONE, NONE)?.check()?;
        self.check()
    }

    pub(super) fn frame(
        &mut self,
        origin: (i32, i32),
        width: usize,
        height: usize,
    ) -> ResultType<Vec<u8>> {
        let (x, y) = origin;
        let (w, h) = self.size();
        ensure!(
            width > 0
                && height > 0
                && width <= w
                && height <= h
                && x >= 0
                && y >= 0
                && x as usize <= w - width
                && y as usize <= h - height,
            "Invalid X11 capture region"
        );
        let c = &self.conn;
        // A root readback here would capture our own cover. Paint uncovered areas
        // black instead of reusing stale pixels from a moved or closed window.
        c.poly_fill_rectangle(self.desktop, self.gc, &[self.bounds])?
            .check()?;
        let children = c.query_tree(self.root)?.reply()?.children;
        for window in children {
            if window != self.overlay && window != self.owner {
                self.paint_window(window)?;
            }
        }
        let mut image = c
            .get_image(
                ImageFormat::Z_PIXMAP,
                self.desktop,
                x as i16,
                y as i16,
                width as u16,
                height as u16,
                u32::MAX,
            )?
            .reply()?;
        ensure!(
            image.depth == 24 && image.data.len() == width * height * 4,
            "Invalid X11 frame layout"
        );
        for alpha in image.data.iter_mut().skip(3).step_by(4) {
            *alpha = 255;
        }
        Ok(image.data)
    }

    fn paint_window(&self, window: Window) -> ResultType<()> {
        let c = &self.conn;
        let attr = match c.get_window_attributes(window)?.reply() {
            Err(ReplyError::X11Error(e)) if e.error_kind == ErrorKind::Window => return Ok(()),
            result => result?,
        };
        if attr.class == WindowClass::INPUT_ONLY || attr.map_state != MapState::VIEWABLE {
            return Ok(());
        }
        let format = *self
            .formats
            .get(&attr.visual)
            .ok_or_else(|| anyhow!("Unsupported X11 window visual"))?;
        let g = match c.get_geometry(window)?.reply() {
            Err(ReplyError::X11Error(e)) if e.error_kind == ErrorKind::Drawable => return Ok(()),
            result => result?,
        };
        let shape = match shape::get_rectangles(c, window, shape::SK::BOUNDING)?.reply() {
            Err(ReplyError::X11Error(e)) if e.error_kind == ErrorKind::Window => return Ok(()),
            result => result?,
        };
        // Named pixmaps include the border and may have undefined pixels
        // outside a shaped window. Clip in window coordinates, not root space.
        let border = i32::from(g.border_width);
        let x = i32::from(g.x) + border;
        let y = i32::from(g.y) + border;
        render::set_picture_clip_rectangles(
            c,
            self.picture,
            x.try_into()?,
            y.try_into()?,
            &shape.rectangles,
        )?
        .check()?;
        let pixmap = c.generate_id()?;
        match composite::name_window_pixmap(c, window, pixmap)?.check() {
            Err(ReplyError::X11Error(e)) if e.error_kind == ErrorKind::Window => return Ok(()),
            Err(ReplyError::X11Error(e)) if e.error_kind == ErrorKind::Match => {
                // A client can unmap between the attributes and naming requests.
                match c.get_window_attributes(window)?.reply() {
                    Err(ReplyError::X11Error(e)) if e.error_kind == ErrorKind::Window => {
                        return Ok(())
                    }
                    Ok(a) if a.map_state != MapState::VIEWABLE => return Ok(()),
                    _ => bail!("Cannot name a live X11 window pixmap"),
                }
            }
            result => result?,
        }
        let src = c.generate_id()?;
        render::create_picture(c, src, pixmap, format, &Default::default())?.check()?;
        c.free_pixmap(pixmap)?.check()?;
        let border = g.border_width.saturating_mul(2);
        render::composite(
            c,
            render::PictOp::OVER,
            src,
            NONE,
            self.picture,
            0,
            0,
            0,
            0,
            g.x,
            g.y,
            g.width.saturating_add(border),
            g.height.saturating_add(border),
        )?
        .check()?;
        render::free_picture(c, src)?.check()?;
        Ok(())
    }
}
