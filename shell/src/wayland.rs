mod actions;
mod ime;
mod input;
mod scale;
mod surface;

use std::env;
use std::error::Error;
use std::ops::ControlFlow;
use std::process;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use calloop::LoopHandle;
use calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::background_effect::{BackgroundEffectHandler, BackgroundEffectState};
use smithay_client_toolkit::compositor::CompositorState;
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::SeatState;
use smithay_client_toolkit::seat::keyboard::Modifiers;
use smithay_client_toolkit::shell::wlr_layer::{LayerShell, LayerSurface};
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};
use tiny_skia::Pixmap;
use wayland_client::globals::GlobalList;
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_shm};
use wayland_client::{Connection, QueueHandle};
use wayland_protocols::ext::background_effect::v1::client::ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::WpFractionalScaleV1;
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_manager_v3::ZwpTextInputManagerV3;
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::ZwpTextInputV3;
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;

use crate::app::{self, State as Launcher};
use crate::session::backend::{BackendClient, BackendEvent, RequestPoll};
use crate::session::ipc;
use crate::wayland::ime::{Pending, TextInputState};
use wayrun_core::wire::{IconShape, ResultItem, SearchResults};
use wayrun_ui::config::{AppearanceConfig, Mode};
use wayrun_ui::icons::{IconCache, IconKey};
use wayrun_ui::markdown::MarkdownCache;
use wayrun_ui::text::TextEngine;
use wayrun_ui::theme;

/// A changed rectangle in physical buffer pixels. `full` means the whole buffer, a
/// zero-size rect means nothing changed; it keeps the two shm buffers in step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Damage {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    full: bool,
}

impl Damage {
    const EMPTY: Damage = Damage {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
        full: false,
    };
    const FULL: Damage = Damage {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
        full: true,
    };

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Self {
        if w <= 0 || h <= 0 {
            Self::EMPTY
        } else {
            Self {
                x,
                y,
                w,
                h,
                full: false,
            }
        }
    }

    fn is_empty(self) -> bool {
        !self.full && (self.w <= 0 || self.h <= 0)
    }

    fn union(self, other: Self) -> Self {
        if self.full || other.full {
            return Self::FULL;
        }
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }

        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = (self.x + self.w).max(other.x + other.w);
        let bottom = (self.y + self.h).max(other.y + other.h);
        Self {
            x,
            y,
            w: right - x,
            h: bottom - y,
            full: false,
        }
    }

    fn add(&mut self, other: Self) {
        *self = self.union(other);
    }

    /// Intersect with a `width`×`height` buffer; `None` when nothing is left.
    /// `full` becomes the whole buffer.
    fn clamped(self, width: u32, height: u32) -> Option<Self> {
        if self.is_empty() {
            return None;
        }
        if self.full {
            return Some(Self::rect(0, 0, width as i32, height as i32));
        }

        let x = self.x.max(0);
        let y = self.y.max(0);
        let right = (self.x + self.w).min(width as i32);
        let bottom = (self.y + self.h).min(height as i32);
        (right > x && bottom > y).then(|| Self::rect(x, y, right - x, bottom - y))
    }
}

pub struct Shell {
    conn: Connection,
    qh: QueueHandle<Shell>,
    loop_handle: LoopHandle<'static, Shell>,
    registry_state: RegistryState,
    compositor_state: CompositorState,
    shm: Shm,
    layer_shell: LayerShell,
    /// Whether the compositor is KWin, whose IME panel and open/close animation
    /// need the surface in a lower layer and a non-normal window type.
    kwin: bool,
    output_state: OutputState,
    seat_state: SeatState,
    effect_state: BackgroundEffectState,
    ime_manager: Option<ZwpTextInputManagerV3>,
    ime: Option<ZwpTextInputV3>,
    /// `wp_fractional_scale_v1`'s manager and per-surface object, with the
    /// viewport, let a 1.25× output render at 1.25× rather than 2×.
    fractional_manager: Option<WpFractionalScaleManagerV1>,
    fractional: Option<WpFractionalScaleV1>,
    viewporter: Option<WpViewporter>,
    viewport: Option<WpViewport>,
    /// The destination the viewport was last set to (the surface's logical
    /// size); the request is double-buffered state, so it is sent on change only.
    viewport_destination: Option<(u32, u32)>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    /// Where the clipboard worker takes a show's read request, and where the
    /// decoded text comes back stamped with that show.
    paste_jobs: mpsc::Sender<u64>,
    /// Bumped on every `open`: a paste that outlived its show is dropped.
    paste_generation: u64,
    modifiers: Modifiers,
    keyboard_focus: bool,
    /// The surface exists only while shown: a toggle is create/destroy.
    layer: Option<LayerSurface>,
    /// Whether the compositor has configured the surface. A layer surface commits
    /// once with no buffer first, and a payload can arrive inside that window.
    configured: bool,
    effect: Option<ExtBackgroundEffectSurfaceV1>,
    pool: Option<SlotPool>,
    /// The second frame's pool and buffer, rebuilt per show: the compositor
    /// releases the current buffer only when the next commit replaces it.
    scratch_pool: Option<SlotPool>,
    /// Two shm buffers reused across presents; `buffer_stale[i]` is what the
    /// pixmap changed since buffer `i` was last written.
    buffers: [Option<Buffer>; 2],
    buffer_stale: [Damage; 2],
    /// The buffer to write next, so the two alternate.
    buffer_next: usize,
    /// Pixmap changes not yet uploaded to any buffer.
    pending_damage: Damage,
    buffer_physical: (u32, u32),
    /// A present was deferred because both buffers were still held by the
    /// compositor; a short timer retries it.
    retry_armed: bool,
    /// The frame as drawn. A blink keeps no second full-size frame: it restores
    /// the pixels under the caret and redraws only the caret.
    pixmap: Option<Pixmap>,
    caret_patch: Option<surface::CaretPatch>,
    /// Chosen from what `wl_shm` advertises, at the first present.
    shm_format: wl_shm::Format,
    format_chosen: bool,
    blur_sent: Option<(i32, i32, i32, i32)>,
    ime_state: TextInputState,
    wheel_accum: f32,
    pending: Pending,
    icons: IconCache,
    text: TextEngine,
    markdown: MarkdownCache,
    app: Launcher,
    backend: BackendClient,
    resident: bool,
    /// `WAYRUN_IME_LOG=1`: every text-input event and the state `done` left; the
    /// preedit path cannot be driven from here, so it is the only diagnosis.
    ime_log: bool,
    started: Instant,
    open_at: Option<Instant>,
    last_present: Option<Instant>,
    first_frame_logged: bool,
    timer_registered: bool,
    /// Whether a `wl_surface.frame` callback is outstanding. Presents are paced to
    /// it, so a burst of input cannot leave buffers in flight.
    frame_pending: bool,
    /// A redraw was asked for while a frame callback was outstanding.
    needs_present: bool,
    /// The retained frame must be laid down whole: a fresh pixmap, a scale or size
    /// change, or the entrance. A settled redraw repaints only the card.
    needs_full: bool,
    last_draw_was_entrance: bool,
    exit: bool,
}

impl Shell {
    pub fn new(
        conn: &Connection,
        qh: &QueueHandle<Shell>,
        handle: &LoopHandle<'static, Shell>,
        globals: &GlobalList,
        paste_jobs: mpsc::Sender<u64>,
        icon_jobs: mpsc::Sender<(u64, IconKey)>,
        backend: BackendClient,
    ) -> Result<Self, Box<dyn Error>> {
        let compositor = CompositorState::bind(globals, qh)?;
        let shm = Shm::bind(globals, qh)?;
        let layer_shell = LayerShell::bind(globals, qh)?;
        let effect_state = BackgroundEffectState::new(globals, qh);
        let ime_manager = ime::bind(globals, qh).ok();
        let fractional = scale::bind(globals, qh);
        let kwin = globals.contents().with_list(|list| {
            list.iter()
                .any(|global| global.interface == "org_kde_plasma_shell")
        });

        Ok(Shell {
            conn: conn.clone(),
            qh: qh.clone(),
            loop_handle: handle.clone(),
            registry_state: RegistryState::new(globals),
            compositor_state: compositor,
            shm,
            layer_shell,
            kwin,
            output_state: OutputState::new(globals, qh),
            seat_state: SeatState::new(globals, qh),
            effect_state,
            ime_manager,
            ime: None,
            fractional_manager: fractional.as_ref().map(|(manager, _)| manager.clone()),
            fractional: None,
            viewporter: fractional.map(|(_, viewporter)| viewporter),
            viewport: None,
            viewport_destination: None,
            keyboard: None,
            pointer: None,
            paste_jobs,
            paste_generation: 0,
            modifiers: Modifiers::default(),
            keyboard_focus: false,
            layer: None,
            configured: false,
            effect: None,
            pool: None,
            scratch_pool: None,
            buffers: [None, None],
            buffer_stale: [Damage::EMPTY, Damage::EMPTY],
            buffer_next: 0,
            pending_damage: Damage::EMPTY,
            buffer_physical: (0, 0),
            retry_armed: false,
            pixmap: None,
            caret_patch: None,
            shm_format: wl_shm::Format::Argb8888,
            format_chosen: false,
            blur_sent: None,
            ime_state: TextInputState::default(),
            wheel_accum: 0.0,
            pending: Pending::default(),
            icons: IconCache::new(icon_jobs),
            text: TextEngine::default(),
            markdown: MarkdownCache::default(),
            app: Launcher::new(),
            backend,
            resident: env::var_os("WAYRUN_RESIDENT").is_some(),
            ime_log: env::var_os("WAYRUN_IME_LOG").is_some(),
            started: Instant::now(),
            open_at: None,
            last_present: None,
            first_frame_logged: false,
            timer_registered: false,
            frame_pending: false,
            needs_present: false,
            needs_full: true,
            last_draw_was_entrance: false,
            exit: false,
        })
    }

    pub fn on_backend(&mut self, event: BackendEvent) {
        match event {
            BackendEvent::Theme(config) => {
                self.icons.drop_tinted();
                self.app.set_system_theme(
                    theme::Theme::from_config(&config),
                    Mode::from_wire(config.mode.as_deref()),
                );
            }
            BackendEvent::Results {
                payload,
                final_payload,
            } => {
                if !self.on_results(payload, final_payload) {
                    return;
                }
            }
            BackendEvent::ImageReady(path) => {
                self.icons.forget(&path);
                self.redraw();
            }
            BackendEvent::Reply { id, error } => {
                if self.backend.accept_reply(id, error) {
                    self.finish_default(id, error.is_none());
                }
                return;
            }
            BackendEvent::Disconnected => {
                eprintln!("wayrun: the core disconnected");
                process::exit(1);
            }
        }
        self.redraw();
    }

    /// A payload from the core; `final_payload` says whether the search ended.
    fn on_results(&mut self, payload: SearchResults<Vec<ResultItem>>, final_payload: bool) -> bool {
        let now = Instant::now();
        if self.layer.is_none() {
            return false;
        }
        match self.app.receive_results(payload, final_payload, now) {
            app::ResultUpdate::Ignored => return false,
            app::ResultUpdate::Applied => {}
            app::ResultUpdate::Submit(launch) => {
                self.launch_row(launch, now);
                return self.layer.is_some();
            }
        }
        self.icons.discard_queued();
        let font = &self.app.presentation.appearance.font;
        let scale = self.app.scale_factor();
        let icon_size = (font.icon() * scale).round() as u32;
        let fg = self.app.presentation.theme.fg;
        let layout = self.app.layout();
        let first = self.app.cursor.first;
        // Ask for what the visible window draws; a row scrolled in later asks
        // when the frame draws it.
        for row in self.app.rows.iter().skip(first).take(layout.max_rows) {
            // Each warm mirrors how the frame draws it: the row icon plain, the
            // action glyphs tinted to their theme colour.
            if let Some(path) = &row.icon {
                self.icons
                    .warm(path, icon_size, row.icon_shape.unwrap_or_default());
            }
            for action in &row.actions {
                if let Some(path) = &action.icon {
                    self.icons
                        .warm_tinted(path, icon_size, fg, IconShape::Square);
                }
            }
        }
        true
    }

    /// A decoded icon came back from the worker: store it and repaint, so a row
    /// that asked for it stops drawing blank.
    pub fn on_icon(&mut self, id: u64, key: IconKey, icon: Option<Pixmap>) {
        if self.icons.insert(id, key, icon) {
            self.redraw();
        }
    }

    /// `theme.toml` changed on disk. Radius, alpha, row count and the font
    /// family can move pixels outside the usual card damage; the next frame is full.
    pub fn on_appearance(&mut self, config: AppearanceConfig, now: Instant) {
        self.icons.drop_tinted();
        self.text.set_family(config.font.family.clone());
        self.app.apply_appearance(config, now);
        self.needs_full = true;
        self.redraw();
    }

    /// A clipboard read came back from its worker thread: insert it at the
    /// caret and search, like any other query change.
    pub fn on_paste(&mut self, generation: u64, text: Option<String>) {
        let Some(text) = text else { return };
        // The read outlives a dismissal; a paste must not land on the next show.
        if generation != self.paste_generation || self.layer.is_none() {
            return;
        }

        // A single-line field, so a pasted newline would otherwise shape a
        // second line inside it.
        let text: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        self.app.insert(text.trim());
        self.ime_field_edited();
        self.redraw();
        self.query_changed();
    }

    pub fn on_ipc(&mut self, command: ipc::Command) {
        let now = Instant::now();
        // `Status` is answered by the connection thread, so it is a no-op here.
        match command {
            ipc::Command::Toggle => {
                if self.layer.is_some() {
                    self.dismiss(now);
                } else if !self.exit {
                    self.open(now);
                }
            }
            ipc::Command::Status => {}
        }
    }

    /// Ask for a redraw. The commit is paced to the compositor's frame callback,
    /// so a burst of events collapses into one commit per frame.
    pub fn redraw(&mut self) {
        self.needs_present = true;
        self.pump();
        self.sync_ime(false);
        let _ = self.conn.flush();
    }

    /// Present if nothing is outstanding: a frame callback pending means the
    /// compositor has not returned the previous frame yet.
    fn pump(&mut self) {
        if self.frame_pending || self.layer.is_none() || !self.configured {
            return;
        }
        let now = Instant::now();
        if !self.needs_present && !self.app.animating(now) {
            return;
        }
        self.present(now);
    }

    fn arm_timer(&mut self) {
        if self.timer_registered {
            return;
        }
        self.timer_registered = true;
        let _ = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(app::CARET_BLINK_MS)),
            |deadline, _, state: &mut Shell| state.on_timer(deadline),
        );
    }

    /// The caret blink. Nothing else needs a timer: the entrance fade runs on
    /// frame callbacks, and a hidden launcher arms neither.
    fn on_timer(&mut self, now: Instant) -> TimeoutAction {
        if self.layer.is_none() {
            self.timer_registered = false;
            return TimeoutAction::Drop;
        }

        if self.keyboard_focus && self.app.preedit.is_none() {
            // A key press restarts the flash: stay on for a whole interval from the
            // last edit, not a free-running timer that could switch off mid-type.
            let phase = now.saturating_duration_since(self.app.caret_at);
            let interval = Duration::from_millis(app::CARET_BLINK_MS);
            if phase < interval {
                self.app.caret_visible = true;
                self.present_caret(now);
                let _ = self.conn.flush();
                return TimeoutAction::ToDuration(interval - phase);
            }

            self.app.caret_visible = !self.app.caret_visible;
            self.present_caret(now);
            let _ = self.conn.flush();
        }

        TimeoutAction::ToDuration(Duration::from_millis(app::CARET_BLINK_MS))
    }

    /// A dismissed one-shot shell still pumps replies until its last request settles.
    pub fn dispatch_wait(&mut self) -> ControlFlow<(), Option<Duration>> {
        let now = Instant::now();
        loop {
            match self.backend.poll_requests(now) {
                RequestPoll::Expired(id) => self.finish_default(id, false),
                RequestPoll::Wait(wait) => return ControlFlow::Continue(Some(wait)),
                RequestPoll::Idle if self.exit => return ControlFlow::Break(()),
                RequestPoll::Idle => return ControlFlow::Continue(None),
            }
        }
    }
}

impl OutputHandler for Shell {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for Shell {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl BackgroundEffectHandler for Shell {
    fn background_effect_state(&mut self) -> &mut BackgroundEffectState {
        &mut self.effect_state
    }

    fn update_capabilities(&mut self) {}
}

impl ProvidesRegistryState for Shell {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    registry_handlers![OutputState, SeatState];
}

delegate_registry!(Shell);
delegate_dispatch2!(Shell);

#[cfg(test)]
mod tests {
    use super::Damage;

    #[test]
    fn damage_unions_and_clamps_to_the_buffer() {
        assert_eq!(Damage::EMPTY.union(Damage::EMPTY), Damage::EMPTY);
        assert_eq!(
            Damage::EMPTY.union(Damage::rect(1, 2, 3, 4)),
            Damage::rect(1, 2, 3, 4)
        );
        assert_eq!(Damage::FULL.union(Damage::rect(1, 2, 3, 4)), Damage::FULL);

        // Two boxes become the box around both.
        let a = Damage::rect(10, 10, 20, 20);
        let b = Damage::rect(40, 5, 10, 40);
        assert_eq!(a.union(b), Damage::rect(10, 5, 40, 40));

        // Clamping trims to the buffer, drops what falls outside, and turns
        // `full` into the whole buffer.
        assert_eq!(
            Damage::rect(-5, -5, 20, 20).clamped(8, 8),
            Some(Damage::rect(0, 0, 8, 8))
        );
        assert_eq!(Damage::rect(100, 100, 5, 5).clamped(8, 8), None);
        assert_eq!(Damage::FULL.clamped(8, 8), Some(Damage::rect(0, 0, 8, 8)));
        assert_eq!(Damage::EMPTY.clamped(8, 8), None);
    }
}
