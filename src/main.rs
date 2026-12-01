//! Alt+` style switcher for COSMIC: cycle between windows of the focused app,
//! showing a popup while Alt is held. Focus moves to the selected window when
//! Alt is released.
//!
//! Usage: cosmic-app-cycle [--prev] [--list]
//!
//! COSMIC intercepts the shortcut itself, so each further Alt+` press spawns a
//! new process. The first process owns the popup and listens on an abstract
//! unix socket; later processes just send "next"/"prev" to it and exit.

use std::{
    io::{Read, Write},
    os::linux::net::SocketAddrExt,
    os::unix::net::{SocketAddr, UnixListener, UnixStream},
    time::{Duration, Instant},
};

use cosmic_protocols::{
    toplevel_info::v1::client::{zcosmic_toplevel_handle_v1 as cth, zcosmic_toplevel_info_v1 as cti},
    toplevel_management::v1::client::zcosmic_toplevel_manager_v1 as ctm,
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_registry,
    delegate_seat, delegate_shm,
    output::{OutputHandler, OutputState},
    reexports::{calloop, calloop_wayland_source::WaylandSource},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        wlr_layer::{KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use wayland_client::{
    event_created_child,
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_seat, wl_shm, wl_surface},
    Connection, Dispatch, Proxy, QueueHandle,
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1 as eth, ext_foreign_toplevel_list_v1 as etl,
};

// ---------- appearance (logical pixels) ----------
const FONT_PX: f32 = 15.0;
const SMALL_PX: f32 = 13.0;
const ROW_H: u32 = 38;
const HEADER_H: u32 = 34;
const PAD: u32 = 10;
const MIN_W: u32 = 360;
const MAX_W: u32 = 760;
const RADIUS: f32 = 14.0;
const BG: [u8; 4] = [0x1e, 0x1e, 0x22, 0xf2]; // rgba
const SEL: [u8; 4] = [0x3d, 0x7a, 0xd6, 0xff];
const FG: [u8; 3] = [0xee, 0xee, 0xee];
const FG_DIM: [u8; 3] = [0x99, 0x99, 0xa0];

unsafe extern "C" {
    fn getuid() -> u32;
}
fn socket_addr() -> SocketAddr {
    let uid = unsafe { getuid() };
    SocketAddr::from_abstract_name(format!("cosmic-app-cycle-{uid}")).unwrap()
}

fn log(msg: &str) {
    if std::env::var("DBG").is_ok() {
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() % 100_000;
        eprintln!("[{ms:>5}] {msg}");
    }
}

#[derive(Default)]
struct Win {
    ext: Option<eth::ExtForeignToplevelHandleV1>,
    cosmic: Option<cth::ZcosmicToplevelHandleV1>,
    app_id: String,
    title: String,
    activated: bool,
    minimized: bool,
    closed: bool,
    got_state: bool,
}

struct App {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    pool: Option<SlotPool>,
    layer: Option<LayerSurface>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    scale: i32,
    configured: bool,

    info: cti::ZcosmicToplevelInfoV1,
    mgr: ctm::ZcosmicToplevelManagerV1,
    wins: Vec<Win>,

    /// indices into `wins` of the windows being cycled, and the selected position
    cycle: Vec<usize>,
    sel: usize,
    alt_seen: bool,
    last_key_step: Option<Instant>,
    last_sock_step: Option<Instant>,
    done: Option<bool>, // Some(true) = switch, Some(false) = cancel

    font: fontdue::Font,
    font_bold: fontdue::Font,
}

impl App {
    fn step(&mut self, forward: bool) {
        let n = self.cycle.len();
        self.sel = if forward { (self.sel + 1) % n } else { (self.sel + n - 1) % n };
        self.draw();
    }

    // If COSMIC both delivers the key to us AND spawns a new process for the
    // same press, the second signal arrives right after the first; drop it.
    fn sock_cmd(&mut self, cmd: &str) {
        if self.last_key_step.is_some_and(|t| t.elapsed() < Duration::from_millis(120)) {
            log("socket step ignored (echo of key)");
            return;
        }
        log(&format!("socket step {cmd}"));
        self.last_sock_step = Some(Instant::now());
        self.step(cmd != "prev");
    }

    fn key_step(&mut self, forward: bool) {
        if self.last_sock_step.is_some_and(|t| t.elapsed() < Duration::from_millis(120)) {
            log("key step ignored (echo of socket)");
            return;
        }
        log("key step");
        self.last_key_step = Some(Instant::now());
        self.step(forward);
    }

    fn logical_size(&self) -> (u32, u32) {
        let mut w = MIN_W;
        for &i in &self.cycle {
            w = w.max(text_width(&self.font, &self.wins[i].title, FONT_PX) as u32 + 4 * PAD + 90);
        }
        (w.min(MAX_W), HEADER_H + ROW_H * self.cycle.len() as u32 + PAD)
    }

    fn draw(&mut self) {
        if !self.configured || self.layer.is_none() {
            return;
        }
        let s = self.scale.max(1) as u32;
        let sf = s as f32;
        let (lw, lh) = self.logical_size();
        let (w, h) = (lw * s, lh * s);
        let pool = self.pool.as_mut().unwrap();
        let (buffer, canvas) = pool.create_buffer(w as i32, h as i32, (w * 4) as i32, wl_shm::Format::Argb8888).expect("buffer");
        let mut c = Canvas { px: canvas, w, h };
        c.clear();
        c.rrect(0.0, 0.0, w as f32, h as f32, RADIUS * sf, BG);

        let app = self.cycle.first().map(|&i| self.wins[i].app_id.as_str()).unwrap_or("");
        let pretty = app.rsplit('.').next().unwrap_or(app);
        let header = format!("{pretty}  ·  {} windows", self.cycle.len());
        c.text(&self.font_bold, &header, SMALL_PX * sf, (2 * PAD * s) as f32, (HEADER_H * s) as f32 * 0.66, FG_DIM, (w - 4 * PAD * s) as f32);

        for (row, &i) in self.cycle.iter().enumerate() {
            let y = ((HEADER_H + row as u32 * ROW_H) * s) as f32;
            let selected = row == self.sel;
            if selected {
                c.rrect((PAD * s) as f32, y + 2.0 * sf, (w - 2 * PAD * s) as f32, (ROW_H - 4) as f32 * sf, 9.0 * sf, SEL);
            }
            let win = &self.wins[i];
            let title = if win.title.is_empty() { "(untitled)" } else { win.title.as_str() };
            let suffix = if win.minimized { "minimized" } else if win.activated { "current" } else { "" };
            let suffix_w = if suffix.is_empty() { 0.0 } else { text_width(&self.font, suffix, SMALL_PX * sf) };
            let gap = if suffix.is_empty() { 0.0 } else { (PAD * s) as f32 };
            let max_title = (w - 4 * PAD * s) as f32 - suffix_w - gap;
            let title = ellipsize(&self.font, title, FONT_PX * sf, max_title);
            let base = y + (ROW_H * s) as f32 * 0.64;
            c.text(&self.font, &title, FONT_PX * sf, (2 * PAD * s) as f32, base, if selected { [255, 255, 255] } else { FG }, max_title);
            if !suffix.is_empty() {
                let x = w as f32 - (2 * PAD * s) as f32 - suffix_w;
                c.text(&self.font, suffix, SMALL_PX * sf, x, base, if selected { [0xdd, 0xe6, 0xf5] } else { FG_DIM }, suffix_w + 1.0);
            }
        }

        let layer = self.layer.as_ref().unwrap();
        let surf = layer.wl_surface();
        layer.set_size(lw, lh);
        surf.set_buffer_scale(s as i32);
        surf.damage_buffer(0, 0, w as i32, h as i32);
        buffer.attach_to(surf).expect("attach");
        layer.commit();
    }

    fn switch_to_selected(&mut self, conn: &Connection) {
        drop(self.layer.take()); // destroy the popup first so focus can move
        let target = &self.wins[self.cycle[self.sel]];
        if let (Some(h), Some(seat)) = (target.cosmic.as_ref(), self.seat_state.seats().next()) {
            if target.minimized {
                self.mgr.unset_minimized(h);
            }
            self.mgr.activate(h, &seat);
        }
        let _ = conn.flush();
    }
}

// ---------- tiny software renderer ----------
struct Canvas<'a> {
    px: &'a mut [u8],
    w: u32,
    h: u32,
}
impl Canvas<'_> {
    fn clear(&mut self) {
        self.px.fill(0);
    }
    /// Blend a color at coverage `a` (0..1) into premultiplied ARGB8888 (bytes B,G,R,A).
    fn blend(&mut self, x: i32, y: i32, rgb: [u8; 3], a: f32) {
        if x < 0 || y < 0 || x as u32 >= self.w || y as u32 >= self.h || a <= 0.0 {
            return;
        }
        let o = ((y as u32 * self.w + x as u32) * 4) as usize;
        let p = &mut self.px[o..o + 4];
        let a = a.min(1.0);
        for (k, ch) in [rgb[2], rgb[1], rgb[0]].iter().enumerate() {
            p[k] = (*ch as f32 * a + p[k] as f32 * (1.0 - a)).round() as u8;
        }
        p[3] = (255.0 * a + p[3] as f32 * (1.0 - a)).round() as u8;
    }
    fn rrect(&mut self, x0: f32, y0: f32, w: f32, h: f32, r: f32, c: [u8; 4]) {
        let alpha = c[3] as f32 / 255.0;
        for y in y0.floor() as i32..(y0 + h).ceil() as i32 {
            for x in x0.floor() as i32..(x0 + w).ceil() as i32 {
                let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                let dx = (x0 + r - px).max(px - (x0 + w - r)).max(0.0);
                let dy = (y0 + r - py).max(py - (y0 + h - r)).max(0.0);
                let d = (dx * dx + dy * dy).sqrt() - r;
                self.blend(x, y, [c[0], c[1], c[2]], (0.5 - d).clamp(0.0, 1.0) * alpha);
            }
        }
    }
    fn text(&mut self, font: &fontdue::Font, s: &str, size: f32, x: f32, baseline: f32, rgb: [u8; 3], max_w: f32) {
        let mut pen = x;
        for ch in s.chars() {
            let (m, bmp) = font.rasterize(ch, size);
            if pen + m.advance_width - x > max_w + 0.5 {
                break;
            }
            let gx = (pen + m.xmin as f32).round() as i32;
            let gy = (baseline - m.height as f32 - m.ymin as f32).round() as i32;
            for yy in 0..m.height {
                for xx in 0..m.width {
                    self.blend(gx + xx as i32, gy + yy as i32, rgb, bmp[yy * m.width + xx] as f32 / 255.0);
                }
            }
            pen += m.advance_width;
        }
    }
}

fn text_width(font: &fontdue::Font, s: &str, size: f32) -> f32 {
    s.chars().map(|c| font.metrics(c, size).advance_width).sum()
}

fn ellipsize(font: &fontdue::Font, s: &str, size: f32, max_w: f32) -> String {
    if text_width(font, s, size) <= max_w {
        return s.to_string();
    }
    let ell = text_width(font, "…", size);
    let (mut out, mut w) = (String::new(), 0.0);
    for c in s.chars() {
        let cw = font.metrics(c, size).advance_width;
        if w + cw + ell > max_w {
            break;
        }
        w += cw;
        out.push(c);
    }
    out.trim_end().to_string() + "…"
}

fn load_font(pattern: &str, fallback: &str) -> fontdue::Font {
    let path = std::process::Command::new("fc-match")
        .args(["-f", "%{file}", pattern])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| fallback.to_string());
    let bytes = std::fs::read(&path).or_else(|_| std::fs::read(fallback)).expect("no font found");
    fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()).expect("font parse")
}

// ---------- main ----------
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let prev = args.iter().any(|a| a == "--prev");
    let list = args.iter().any(|a| a == "--list");
    let cmd = if prev { "prev" } else { "next" };

    // If a switcher popup is already up, just tell it to step and exit.
    let listener = if list {
        None
    } else {
        if let Ok(mut s) = UnixStream::connect_addr(&socket_addr()) {
            let _ = s.write_all(cmd.as_bytes());
            return;
        }
        match UnixListener::bind_addr(&socket_addr()) {
            Ok(l) => Some(l),
            Err(_) => {
                if let Ok(mut s) = UnixStream::connect_addr(&socket_addr()) {
                    let _ = s.write_all(cmd.as_bytes());
                }
                return;
            }
        }
    };

    let conn = Connection::connect_to_env().expect("no wayland connection");
    let (globals, mut queue) = registry_queue_init::<App>(&conn).expect("registry");
    let qh = queue.handle();

    let _list: etl::ExtForeignToplevelListV1 = globals.bind(&qh, 1..=1, ()).expect("ext_foreign_toplevel_list_v1 missing");
    let info: cti::ZcosmicToplevelInfoV1 = globals.bind(&qh, 2..=3, ()).expect("zcosmic_toplevel_info_v1 missing");
    let mgr: ctm::ZcosmicToplevelManagerV1 = globals.bind(&qh, 1..=4, ()).expect("zcosmic_toplevel_manager_v1 missing");

    let mut app = App {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        compositor: CompositorState::bind(&globals, &qh).expect("wl_compositor"),
        layer_shell: LayerShell::bind(&globals, &qh).expect("layer shell"),
        shm: Shm::bind(&globals, &qh).expect("wl_shm"),
        pool: None,
        layer: None,
        keyboard: None,
        scale: 1,
        configured: false,
        info,
        mgr,
        wins: Vec::new(),
        cycle: Vec::new(),
        sel: 0,
        alt_seen: false,
        last_key_step: None,
        last_sock_step: None,
        done: None,
        font: load_font("sans", "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf"),
        font_bold: load_font("sans:bold", "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf"),
    };

    queue.roundtrip(&mut app).unwrap(); // toplevels, titles, app_ids, seats
    for i in 0..app.wins.len() {
        let ext = app.wins[i].ext.clone().unwrap();
        app.wins[i].cosmic = Some(app.info.get_cosmic_toplevel(&ext, &qh, i));
    }
    // cosmic-comp sends handle state on its next refresh, not immediately
    let t0 = Instant::now();
    while !app.wins.iter().any(|w| w.got_state) && t0.elapsed() < Duration::from_millis(500) {
        std::thread::sleep(Duration::from_millis(5));
        queue.roundtrip(&mut app).unwrap();
    }
    log(&format!("window state after {:?}", t0.elapsed()));

    let live: Vec<usize> = (0..app.wins.len()).filter(|&i| !app.wins[i].closed).collect();
    if list {
        for &i in &live {
            let w = &app.wins[i];
            println!("{} {:<28} {}{}", if w.activated { "*" } else { " " }, w.app_id, w.title, if w.minimized { " (minimized)" } else { "" });
        }
        return;
    }

    let Some(&cur) = live.iter().find(|&&i| app.wins[i].activated) else { return };
    let app_id = app.wins[cur].app_id.clone();
    app.cycle = live.iter().copied().filter(|&i| app.wins[i].app_id == app_id).collect();
    if app.cycle.len() < 2 {
        return;
    }
    let n = app.cycle.len();
    let pos = app.cycle.iter().position(|&i| i == cur).unwrap();
    app.sel = if prev { (pos + n - 1) % n } else { (pos + 1) % n };

    // The popup: an overlay layer surface centered on screen, grabbing the keyboard.
    let surface = app.compositor.create_surface(&qh);
    let layer = app.layer_shell.create_layer_surface(&qh, surface, Layer::Overlay, Some("cosmic-app-cycle"), None);
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    let (w, h) = app.logical_size();
    layer.set_size(w, h);
    layer.commit();
    app.pool = Some(SlotPool::new((w * h * 4) as usize, &app.shm).expect("shm pool"));
    app.layer = Some(layer);

    let mut ev: calloop::EventLoop<App> = calloop::EventLoop::try_new().unwrap();
    WaylandSource::new(conn.clone(), queue).insert(ev.handle()).unwrap();

    let (tx, rx) = calloop::channel::channel::<String>();
    ev.handle()
        .insert_source(rx, |e, _, app: &mut App| {
            if let calloop::channel::Event::Msg(m) = e {
                app.sock_cmd(&m);
            }
        })
        .unwrap();
    let listener = listener.unwrap();
    std::thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let mut buf = String::new();
            let _ = s.read_to_string(&mut buf);
            if tx.send(buf).is_err() {
                break;
            }
        }
    });

    let started = Instant::now();
    loop {
        ev.dispatch(Duration::from_millis(20), &mut app).unwrap();
        if app.done.is_none() && !app.alt_seen && started.elapsed() > Duration::from_secs(1) {
            log("never saw Alt held; switching");
            app.done = Some(true);
        }
        if started.elapsed() > Duration::from_secs(60) {
            app.done = Some(false);
        }
        match app.done {
            Some(true) => return app.switch_to_selected(&conn),
            Some(false) => return,
            None => {}
        }
    }
}

// ---------- toplevel protocol handlers ----------
impl Dispatch<etl::ExtForeignToplevelListV1, ()> for App {
    fn event(s: &mut Self, _: &etl::ExtForeignToplevelListV1, e: etl::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let etl::Event::Toplevel { toplevel } = e {
            s.wins.push(Win { ext: Some(toplevel), ..Default::default() });
        }
    }
    event_created_child!(App, etl::ExtForeignToplevelListV1, [
        etl::EVT_TOPLEVEL_OPCODE => (eth::ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<eth::ExtForeignToplevelHandleV1, ()> for App {
    fn event(s: &mut Self, h: &eth::ExtForeignToplevelHandleV1, e: eth::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let Some(w) = s.wins.iter_mut().find(|w| w.ext.as_ref() == Some(h)) {
            match e {
                eth::Event::AppId { app_id } => w.app_id = app_id,
                eth::Event::Title { title } => w.title = title,
                eth::Event::Closed => w.closed = true,
                _ => {}
            }
        }
    }
}

impl Dispatch<cth::ZcosmicToplevelHandleV1, usize> for App {
    fn event(s: &mut Self, _: &cth::ZcosmicToplevelHandleV1, e: cth::Event, idx: &usize, _: &Connection, _: &QueueHandle<Self>) {
        if let cth::Event::State { state } = e {
            let states: Vec<u32> = state.chunks_exact(4).map(|c| u32::from_ne_bytes(c.try_into().unwrap())).collect();
            let w = &mut s.wins[*idx];
            w.activated = states.contains(&(cth::State::Activated as u32));
            w.minimized = states.contains(&(cth::State::Minimized as u32));
            w.got_state = true;
        }
    }
}

macro_rules! ignore {
    ($($t:ty),*) => {$(
        impl Dispatch<$t, ()> for App {
            fn event(_: &mut Self, _: &$t, _: <$t as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
ignore!(cti::ZcosmicToplevelInfoV1, ctm::ZcosmicToplevelManagerV1);

// ---------- sctk handlers ----------
impl CompositorHandler for App {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, f: i32) {
        self.scale = f;
        self.draw();
    }
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.done = Some(false);
    }
    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface, _: LayerSurfaceConfigure, _: u32) {
        if !self.configured {
            self.configured = true;
            self.draw();
        }
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, cap: Capability) {
        if cap == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = self.seat_state.get_keyboard(qh, &seat, None).ok();
        }
    }
    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, _: Capability) {}
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for App {
    fn enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32, _: &[u32], syms: &[Keysym]) {
        log(&format!("keyboard enter, held: {syms:?}"));
    }
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32) {
        log("keyboard leave");
        if self.done.is_none() {
            self.done = Some(false);
        }
    }
    fn press_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, ev: KeyEvent) {
        log(&format!("press {:?}", ev.keysym));
        match ev.keysym {
            Keysym::grave | Keysym::Tab | Keysym::Right | Keysym::Down => self.key_step(true),
            Keysym::asciitilde | Keysym::ISO_Left_Tab | Keysym::Left | Keysym::Up => self.key_step(false),
            Keysym::Escape => self.done = Some(false),
            Keysym::Return | Keysym::KP_Enter => self.done = Some(true),
            _ => {}
        }
    }
    fn repeat_key(&mut self, c: &Connection, qh: &QueueHandle<Self>, k: &wl_keyboard::WlKeyboard, s: u32, ev: KeyEvent) {
        self.press_key(c, qh, k, s, ev);
    }
    fn release_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, ev: KeyEvent) {
        if matches!(ev.keysym, Keysym::Alt_L | Keysym::Alt_R | Keysym::Meta_L | Keysym::Meta_R) {
            log("alt released");
            self.done = Some(true);
        }
    }
    fn update_modifiers(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, m: Modifiers, _: RawModifiers, _: u32) {
        log(&format!("modifiers alt={}", m.alt));
        if m.alt {
            self.alt_seen = true;
        } else if self.done.is_none() {
            self.done = Some(true);
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(App);
delegate_output!(App);
delegate_shm!(App);
delegate_seat!(App);
delegate_keyboard!(App);
delegate_layer!(App);
delegate_registry!(App);
