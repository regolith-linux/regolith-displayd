//! The "Keep these display settings?" prompt.
//!
//! After a persistent change, the daemon runs itself again as
//! `regolith-displayd --confirm-prompt <output> <milliseconds>` (see
//! [`PROMPT_ARG`]). That process shows the prompt on `<output>` as a
//! wlr-layer-shell surface on the overlay layer, so that it shows above
//! fullscreen windows, with exclusive keyboard interactivity, so that it gets
//! the keys without a click even while a fullscreen window has focus. It
//! counts the seconds left down to zero.
//!
//! It tells the daemon what happens on its standard output, one word a line:
//! `ready` once the prompt is on screen and has the keyboard, then `keep`
//! (Enter or keypad Enter) or `revert` (Escape). It exits after answering,
//! when its time is up or when its surface is closed. The daemon owns the
//! timeout and the configuration: the prompt only asks.
//!
//! The text is drawn with DejaVu Sans wherever fontconfig finds it, and
//! otherwise with the first face in fontconfig's order for `sans-serif` that
//! can draw it (see [`find_font`]). The font is looked up in the background
//! while the prompt maps its surface, and the text appears once it is found.

use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use fontconfig_sys as fc;
use fontconfig_sys::constants::{FC_FAMILY, FC_FILE, FC_INDEX};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_registry,
    delegate_seat, delegate_shm,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{
            channel,
            timer::{TimeoutAction, Timer},
            EventLoop,
        },
        calloop_wayland_source::WaylandSource,
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use std::ffi::{CStr, CString, OsString};
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::ptr::{self, NonNull};
use std::time::{Duration, Instant};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_callback, wl_keyboard, wl_output, wl_seat, wl_shm, wl_surface},
    Connection, Dispatch, QueueHandle,
};

/// The command line argument that makes `regolith-displayd` show the prompt.
pub const PROMPT_ARG: &str = "--confirm-prompt";

const WIDTH: u32 = 560;
const HEIGHT: u32 = 150;
const BORDER: u32 = 3;
const BACKGROUND: u32 = 0xff2b2b2b;
const FRAME: u32 = 0xffe0e0e0;
/// The family the text is drawn with, wherever fontconfig finds it.
const FAMILY: &str = "DejaVu Sans";
/// The pattern whose fontconfig order gives the faces to fall back to.
const FALLBACK: &str = "sans-serif";
const QUESTION: &str = "Keep these display settings?";
const COUNTDOWN: &str = "Settings changes will revert in";
const HINT: &str = "Enter: Keep Changes      Esc: Revert Settings";

/// What the user answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Keep,
    Revert,
}

impl Answer {
    /// The answer a line of the prompt's output gives, if any.
    pub fn from_line(line: &str) -> Option<Answer> {
        match line.trim() {
            "keep" => Some(Answer::Keep),
            "revert" => Some(Answer::Revert),
            _ => None,
        }
    }

    fn word(self) -> &'static str {
        match self {
            Answer::Keep => "keep",
            Answer::Revert => "revert",
        }
    }
}

/// The answer that a key gives: Enter keeps, Escape reverts.
pub fn answer_for_key(key: Keysym) -> Option<Answer> {
    match key {
        Keysym::Return | Keysym::KP_Enter => Some(Answer::Keep),
        Keysym::Escape => Some(Answer::Revert),
        _ => None,
    }
}

/// The number of whole seconds to show for `left`: 19.2 s left shows 20.
pub fn seconds_shown(left: Duration) -> u64 {
    left.as_millis().div_ceil(1000) as u64
}

/// How long until the number shown for `left` goes down by one.
fn until_next_second(left: Duration) -> Duration {
    let millis = left.as_millis() as u64;
    match millis % 1000 {
        0 => Duration::from_millis(1000.min(millis.max(1))),
        rest => Duration::from_millis(rest),
    }
}

/// Run the prompt for `output` with `millis` milliseconds left, and return
/// the process exit code.
pub fn run_prompt(output: &str, millis: u64) -> i32 {
    match run(output, Duration::from_millis(millis)) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("regolith-displayd: cannot show the confirmation prompt: {e}");
            1
        }
    }
}

struct Prompt {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    shm: Shm,
    pool: SlotPool,
    layer: Option<LayerSurface>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    configured: bool,
    announced: bool,
    deadline: Instant,
    shown: u64,
    done: bool,
    font: Option<FontVec>,
}

fn run(output: &str, left: Duration) -> Result<(), Box<dyn std::error::Error>> {
    // fontconfig can take a while on a cold cache: look the font up while
    // the surface maps, and draw the text once it is there.
    let (found, font) = channel::channel();
    std::thread::spawn(move || {
        let font = FontConfig::system()
            .and_then(|config| find_font(|pattern| config.faces(pattern)))
            .map(|(_, font)| font);
        let _ = found.send(font);
    });
    let conn = Connection::connect_to_env()?;
    let (globals, mut event_queue) = registry_queue_init(&conn)?;
    let qh: QueueHandle<Prompt> = event_queue.handle();
    let compositor = CompositorState::bind(&globals, &qh)?;
    let layer_shell = LayerShell::bind(&globals, &qh)?;
    let shm = Shm::bind(&globals, &qh)?;
    let pool = SlotPool::new((WIDTH * HEIGHT * 4) as usize, &shm)?;
    let deadline = Instant::now() + left;
    let mut prompt = Prompt {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        shm,
        pool,
        layer: None,
        keyboard: None,
        configured: false,
        announced: false,
        deadline,
        shown: seconds_shown(left),
        done: false,
        font: None,
    };
    // The outputs' names, and the seat's keyboard.
    event_queue.roundtrip(&mut prompt)?;
    event_queue.roundtrip(&mut prompt)?;
    let target = prompt.output_state.outputs().find(|o| {
        prompt
            .output_state
            .info(o)
            .and_then(|info| info.name)
            .is_some_and(|name| name == output)
    });
    let surface = compositor.create_surface(&qh);
    // The overlay layer shows above fullscreen windows; the top layer doesn't.
    let layer = layer_shell.create_layer_surface(
        &qh,
        surface,
        Layer::Overlay,
        Some("regolith-display-confirm"),
        target.as_ref(),
    );
    // Centred on the output.
    layer.set_anchor(Anchor::empty());
    // Exclusive: the keys come here at once, even from a fullscreen window.
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    layer.set_size(WIDTH, HEIGHT);
    layer.commit();
    prompt.layer = Some(layer);

    let mut event_loop: EventLoop<Prompt> = EventLoop::try_new()?;
    WaylandSource::new(conn.clone(), event_queue)
        .insert(event_loop.handle())
        .map_err(|e| e.to_string())?;
    event_loop
        .handle()
        .insert_source(font, |event, _, p| match event {
            channel::Event::Msg(Some(font)) => {
                p.font = Some(font);
                p.draw();
            }
            channel::Event::Msg(None) if !p.done => {
                eprintln!(
                    "regolith-displayd: no usable font, the confirmation prompt shows no text"
                );
            }
            _ => {}
        })
        .map_err(|e| e.to_string())?;
    event_loop
        .handle()
        .insert_source(Timer::from_duration(until_next_second(left)), |_, _, p| {
            let left = p.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                p.done = true;
                return TimeoutAction::Drop;
            }
            let shown = seconds_shown(left);
            if shown != p.shown {
                p.shown = shown;
                p.draw();
            }
            TimeoutAction::ToDuration(until_next_second(left))
        })
        .map_err(|e| e.to_string())?;
    while !prompt.done {
        event_loop.dispatch(Duration::from_millis(500), &mut prompt)?;
    }
    Ok(())
}

impl Prompt {
    /// Tell the daemon `word`. A daemon that is gone can't use the prompt.
    fn tell(&mut self, word: &str) {
        let mut out = std::io::stdout().lock();
        if writeln!(out, "{word}").and_then(|_| out.flush()).is_err() {
            self.done = true;
        }
    }

    fn answer(&mut self, answer: Answer) {
        if !self.done {
            self.tell(answer.word());
            self.done = true;
        }
    }

    fn draw(&mut self) {
        if !self.configured {
            return;
        }
        let Some(layer) = self.layer.as_ref() else {
            return;
        };
        let stride = WIDTH as i32 * 4;
        let Ok((buffer, canvas)) = self.pool.create_buffer(
            WIDTH as i32,
            HEIGHT as i32,
            stride,
            wl_shm::Format::Argb8888,
        ) else {
            return;
        };
        for (i, px) in canvas.chunks_exact_mut(4).enumerate() {
            let x = i as u32 % WIDTH;
            let y = i as u32 / WIDTH;
            let frame = x < BORDER || y < BORDER || x >= WIDTH - BORDER || y >= HEIGHT - BORDER;
            px.copy_from_slice(&(if frame { FRAME } else { BACKGROUND }).to_le_bytes());
        }
        let countdown = format!(
            "{COUNTDOWN} {} second{}",
            self.shown,
            if self.shown == 1 { "" } else { "s" }
        );
        let lines = [
            (QUESTION, 26.0, 20.0),
            (countdown.as_str(), 20.0, 66.0),
            (HINT, 18.0, 106.0),
        ];
        if let Some(font) = &self.font {
            for (text, size, top) in lines {
                draw_text(canvas, font, text, size, 20.0, top);
            }
        }
        let surface = layer.wl_surface();
        surface.damage_buffer(0, 0, WIDTH as i32, HEIGHT as i32);
        if buffer.attach_to(surface).is_ok() {
            layer.commit();
        }
    }
}

/// A fontconfig configuration and the fonts it knows.
struct FontConfig(NonNull<fc::FcConfig>);

impl FontConfig {
    /// The system's configuration, the one `fc-match` reads.
    fn system() -> Option<FontConfig> {
        // SAFETY: this returns a new configuration that the caller owns, or
        // null.
        NonNull::new(unsafe { fc::FcInitLoadConfigAndFonts() }).map(FontConfig)
    }

    /// The faces for `pattern`, best match first, as `fc-match -a` lists
    /// them. Faces without a file are left out.
    fn faces(&self, pattern: &str) -> Vec<Candidate> {
        let Ok(name) = CString::new(pattern) else {
            return Vec::new();
        };
        let config = self.0.as_ptr();
        let mut faces = Vec::new();
        // SAFETY: every pattern and font set is used only while it is alive
        // and destroyed once, and the strings read from a pattern are copied
        // before it is destroyed.
        unsafe {
            let pattern = fc::FcNameParse(name.as_ptr().cast());
            if pattern.is_null() {
                return faces;
            }
            fc::FcConfigSubstitute(config, pattern, fc::FcMatchPattern);
            fc::FcDefaultSubstitute(pattern);
            let mut result = fc::FcResultNoMatch;
            let sorted = fc::FcFontSort(config, pattern, 0, ptr::null_mut(), &mut result);
            if let Some(set) = sorted.as_ref() {
                let count = usize::try_from(set.nfont).unwrap_or(0);
                for i in 0..if set.fonts.is_null() { 0 } else { count } {
                    let font = fc::FcFontRenderPrepare(config, pattern, *set.fonts.add(i));
                    if !font.is_null() {
                        faces.extend(candidate(font));
                        fc::FcPatternDestroy(font);
                    }
                }
                fc::FcFontSetSortDestroy(sorted);
            }
            fc::FcPatternDestroy(pattern);
        }
        faces
    }
}

impl Drop for FontConfig {
    fn drop(&mut self) {
        // SAFETY: the configuration is ours and nothing uses it any more.
        unsafe { fc::FcConfigDestroy(self.0.as_ptr()) }
    }
}

/// The face that `font`, a pattern fontconfig prepared, describes.
///
/// # Safety
///
/// `font` must be a valid pattern.
unsafe fn candidate(font: *mut fc::FcPattern) -> Option<Candidate> {
    let string = |object: &CStr, n| {
        let mut value = ptr::null_mut();
        let found = fc::FcPatternGetString(font, object.as_ptr(), n, &mut value);
        (found == fc::FcResultMatch && !value.is_null())
            .then(|| CStr::from_ptr(value.cast()).to_bytes().to_vec())
    };
    let file = string(FC_FILE, 0).filter(|file| !file.is_empty())?;
    let mut index = 0;
    fc::FcPatternGetInteger(font, FC_INDEX.as_ptr(), 0, &mut index);
    let families = (0..)
        .map_while(|n| string(FC_FAMILY, n))
        .map(|family| String::from_utf8_lossy(&family).into_owned())
        .collect();
    Some(Candidate {
        file: PathBuf::from(OsString::from_vec(file)),
        index: u32::try_from(index).unwrap_or(0),
        families,
    })
}

/// A face that fontconfig lists.
#[derive(Debug, Clone, PartialEq)]
struct Candidate {
    file: PathBuf,
    /// The index fontconfig gives: the face in a collection in the low 16
    /// bits, a named instance of a variable font in the high ones.
    index: u32,
    families: Vec<String>,
}

impl Candidate {
    /// The face, if it can draw all of the prompt's text.
    fn load(&self) -> Option<FontVec> {
        let data = std::fs::read(&self.file).ok()?;
        // A named instance is drawn at the font's default coordinates.
        let font = FontVec::try_from_vec_and_index(data, self.index & 0xffff).ok()?;
        can_draw(&font).then_some(font)
    }
}

/// The font for the prompt's text: the first face of DejaVu Sans that can
/// draw it, in fontconfig's order for the family, or else the first face in
/// fontconfig's order for `sans-serif` that can. `list` gives the faces for
/// a pattern, as [`FontConfig::faces`] does. Bitmap faces, faces without
/// outlines and faces that lack a character of the text are passed over.
fn find_font(list: impl Fn(&str) -> Vec<Candidate>) -> Option<(PathBuf, FontVec)> {
    let load = |c: Candidate| c.load().map(|font| (c.file, font));
    list(FAMILY)
        .into_iter()
        .filter(|c| c.families.iter().any(|f| f == FAMILY))
        .find_map(load)
        .or_else(|| list(FALLBACK).into_iter().find_map(load))
}

/// Whether `font` has a glyph for every character the prompt shows. Without
/// one, the character would be drawn as the face's missing-glyph box, or not
/// at all. The space needs a glyph too, but no outline.
fn can_draw(font: &impl Font) -> bool {
    let text = format!("{QUESTION}{COUNTDOWN}0123456789seconds{HINT}");
    text.chars().all(|c| {
        let id = font.glyph_id(c);
        id.0 != 0 && (c.is_whitespace() || font.outline(id).is_some())
    })
}

/// Draw `text` in light grey on the background, with its top at `top`.
fn draw_text(canvas: &mut [u8], font: &impl Font, text: &str, size: f32, left: f32, top: f32) {
    let scaled = font.as_scaled(PxScale::from(size));
    let mut x = left;
    let baseline = top + scaled.ascent();
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        let glyph = id.with_scale_and_position(size, ab_glyph::point(x, baseline));
        x += scaled.h_advance(id);
        let Some(outline) = font.outline_glyph(glyph) else {
            continue;
        };
        let bounds = outline.px_bounds();
        outline.draw(|gx, gy, coverage| {
            let px = bounds.min.x as i32 + gx as i32;
            let py = bounds.min.y as i32 + gy as i32;
            if px < 0 || py < 0 || px >= WIDTH as i32 || py >= HEIGHT as i32 {
                return;
            }
            let i = ((py as u32 * WIDTH + px as u32) * 4) as usize;
            let v = (0x2b as f32 + (0xf0 - 0x2b) as f32 * coverage.min(1.0)) as u8;
            canvas[i..i + 4].copy_from_slice(&[v, v, v, 0xff]);
        });
    }
}

impl CompositorHandler for Prompt {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for Prompt {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for Prompt {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        // The output went away: the daemon's timeout still applies.
        self.done = true;
    }

    fn configure(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        _: &LayerSurface,
        _: LayerSurfaceConfigure,
        _: u32,
    ) {
        let first = !self.configured;
        self.configured = true;
        self.draw();
        if first {
            // Once the compositor has handled the first frame, the prompt is
            // mapped and has the keyboard: the sync's reply says so.
            conn.display().sync(qh, ());
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Prompt {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            if !state.announced {
                state.announced = true;
                state.tell("ready");
            }
        }
    }
}

impl SeatHandler for Prompt {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = self.seat_state.get_keyboard(qh, &seat, None).ok();
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard {
            if let Some(keyboard) = self.keyboard.take() {
                keyboard.release();
            }
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for Prompt {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }
    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
    }
    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        if let Some(answer) = answer_for_key(event.keysym) {
            self.answer(answer);
        }
    }
    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }
    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: Modifiers,
        _: u32,
    ) {
    }
}

impl ShmHandler for Prompt {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for Prompt {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(Prompt);
delegate_output!(Prompt);
delegate_shm!(Prompt);
delegate_seat!(Prompt);
delegate_keyboard!(Prompt);
delegate_layer!(Prompt);
delegate_registry!(Prompt);

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    #[test]
    fn enter_keeps_and_escape_reverts() {
        assert_eq!(answer_for_key(Keysym::Return), Some(Answer::Keep));
        assert_eq!(answer_for_key(Keysym::KP_Enter), Some(Answer::Keep));
        assert_eq!(answer_for_key(Keysym::Escape), Some(Answer::Revert));
        assert_eq!(answer_for_key(Keysym::space), None);
    }

    #[test]
    fn answers_read_back() {
        for answer in [Answer::Keep, Answer::Revert] {
            assert_eq!(
                Answer::from_line(&format!("{}\n", answer.word())),
                Some(answer)
            );
        }
        assert_eq!(Answer::from_line("ready"), None);
    }

    #[test]
    fn countdown_rounds_up() {
        assert_eq!(seconds_shown(Duration::from_millis(20_000)), 20);
        assert_eq!(seconds_shown(Duration::from_millis(19_001)), 20);
        assert_eq!(seconds_shown(Duration::from_millis(19_000)), 19);
        assert_eq!(seconds_shown(Duration::from_millis(1)), 1);
        assert_eq!(seconds_shown(Duration::ZERO), 0);
        assert_eq!(
            until_next_second(Duration::from_millis(19_250)),
            Duration::from_millis(250)
        );
        assert_eq!(
            until_next_second(Duration::from_millis(19_000)),
            Duration::from_millis(1000)
        );
    }

    impl FontConfig {
        /// The configuration in `file` alone, with the fonts it names.
        fn from_file(file: &Path) -> Option<FontConfig> {
            let file = CString::new(file.as_os_str().as_bytes()).ok()?;
            // SAFETY: the new configuration is owned by the FontConfig, which
            // destroys it.
            let config = FontConfig(NonNull::new(unsafe { fc::FcConfigCreate() })?);
            // SAFETY: the configuration and the file name are valid.
            let loaded = unsafe {
                fc::FcConfigParseAndLoad(config.0.as_ptr(), file.as_ptr().cast(), 1) != 0
                    && fc::FcConfigBuildFonts(config.0.as_ptr()) != 0
            };
            loaded.then_some(config)
        }
    }

    /// The file of fontconfig's best match for `pattern` on this system, if
    /// fontconfig and a font of `family` are there.
    fn system_font(pattern: &str, family: &str) -> Option<PathBuf> {
        let found = FontConfig::system()?.faces(pattern).into_iter().next()?;
        found
            .families
            .iter()
            .any(|f| f == family)
            .then_some(found.file)
    }

    /// The file of a face on this system, of another family than DejaVu Sans,
    /// that can draw the prompt's text.
    fn other_system_font() -> Option<PathBuf> {
        FontConfig::system()?
            .faces("monospace")
            .into_iter()
            .filter(|c| !c.families.iter().any(|f| f == FAMILY))
            .find(|c| c.load().is_some())
            .map(|c| c.file)
    }

    /// A fontconfig stand-in that answers `answers` for their patterns.
    fn listing(answers: &[(&str, &[(&str, &PathBuf)])]) -> impl Fn(&str) -> Vec<Candidate> {
        let answers: Vec<(String, Vec<Candidate>)> = answers
            .iter()
            .map(|(pattern, faces)| {
                let faces = faces
                    .iter()
                    .map(|(family, file)| Candidate {
                        file: file.to_path_buf(),
                        index: 0,
                        families: vec![family.to_string()],
                    })
                    .collect();
                (pattern.to_string(), faces)
            })
            .collect();
        move |pattern| {
            answers
                .iter()
                .find(|(p, _)| p == pattern)
                .map(|(_, faces)| faces.clone())
                .unwrap_or_default()
        }
    }

    #[test]
    fn dejavu_sans_comes_first_and_unusable_faces_are_passed_over() {
        let (Some(sans), Some(other)) = (
            system_font("DejaVu Sans", "DejaVu Sans"),
            other_system_font(),
        ) else {
            eprintln!("note: fc-match, DejaVu Sans or another font is missing, not checked");
            return;
        };
        let missing = PathBuf::from("/nonexistent/font.ttf");
        let not_a_font = PathBuf::from("/proc/self/cmdline");

        // DejaVu Sans, although fontconfig puts another family first for
        // sans-serif.
        let list = listing(&[
            ("DejaVu Sans", &[("DejaVu Sans", &sans)]),
            ("sans-serif", &[("Other", &other), ("DejaVu Sans", &sans)]),
        ]);
        assert_eq!(find_font(list).map(|(file, _)| file), Some(sans.clone()));

        // A DejaVu Sans that can't be loaded counts as none: then the first
        // face for sans-serif that loads, in fontconfig's order.
        let list = listing(&[
            (
                "DejaVu Sans",
                &[("DejaVu Sans", &missing), ("DejaVu Sans", &not_a_font)],
            ),
            (
                "sans-serif",
                &[
                    ("Missing", &missing),
                    ("Bogus", &not_a_font),
                    ("Other", &other),
                ],
            ),
        ]);
        assert_eq!(find_font(list).map(|(file, _)| file), Some(other.clone()));

        // What fontconfig substitutes for DejaVu Sans isn't DejaVu Sans.
        let list = listing(&[
            ("DejaVu Sans", &[("Other", &other)]),
            ("sans-serif", &[("DejaVu Sans", &sans)]),
        ]);
        assert_eq!(find_font(list).map(|(file, _)| file), Some(sans));

        // Nothing usable, or no fontconfig at all.
        let list = listing(&[
            ("DejaVu Sans", &[]),
            ("sans-serif", &[("Missing", &missing)]),
        ]);
        assert!(find_font(list).is_none());
        assert!(find_font(|_| Vec::new()).is_none());
    }

    #[test]
    fn dejavu_sans_is_found_in_any_font_directory() {
        let Some(sans) = system_font("DejaVu Sans", "DejaVu Sans") else {
            eprintln!("note: fontconfig or DejaVu Sans is missing, not checked");
            return;
        };
        let dir = std::env::temp_dir().join(format!("displayd-font-test-{}", std::process::id()));
        // The faces fontconfig finds for `FAMILY` and `FALLBACK` with a
        // configuration that knows only the fonts in `fonts`, and the font.
        let only_in = |fonts: &str| {
            let config = dir.join(format!("{fonts}.conf"));
            std::fs::create_dir_all(dir.join(fonts)).unwrap();
            std::fs::write(
                &config,
                format!(
                    "<?xml version=\"1.0\"?>\n<fontconfig><dir>{}</dir><cachedir>{}</cachedir></fontconfig>\n",
                    dir.join(fonts).display(),
                    dir.join("cache").display()
                ),
            )
            .unwrap();
            let config =
                FontConfig::from_file(&config).expect("fontconfig reads the configuration");
            let faces = [FAMILY, FALLBACK].map(|pattern| config.faces(pattern));
            let font = find_font(|pattern| config.faces(pattern)).map(|(file, _)| file);
            (faces, font)
        };
        // Fedora's layout, which the prompt used to miss.
        let fedora = dir.join("fedora/dejavu-sans-fonts/DejaVuSans.ttf");
        std::fs::create_dir_all(fedora.parent().unwrap()).unwrap();
        std::fs::copy(&sans, &fedora).unwrap();
        let (faces, found) = only_in("fedora");
        // Any byte in the file name.
        let odd = dir.join(OsString::from_vec(b"odd/it's\nodd \xff.ttf".to_vec()));
        std::fs::create_dir_all(odd.parent().unwrap()).unwrap();
        std::fs::copy(&sans, &odd).unwrap();
        let (_, found_odd) = only_in("odd");
        // Without a font, there is nothing to draw with.
        let (no_faces, none) = only_in("empty");
        std::fs::remove_dir_all(&dir).unwrap();

        // fontconfig gives the face's file, index and families, for the
        // family and for what it falls back to.
        let face = Candidate {
            file: fedora.clone(),
            index: 0,
            families: vec![FAMILY.into()],
        };
        assert_eq!(faces, [[face.clone()], [face]]);
        assert_eq!(found, Some(fedora));
        assert_eq!(found_odd, Some(odd));
        assert_eq!(no_faces, [[], []]);
        assert!(none.is_none());
    }
}
