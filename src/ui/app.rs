use std::cell::Cell;
use std::collections::HashMap;
use std::io::stdout;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, NaiveDate};
use color_eyre::eyre::Result;
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use crossterm::style::Stylize;
use futures::StreamExt;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::prelude::CrosstermBackend;
use ratatui::widgets::{Block, Padding, Wrap};
use ratatui::{DefaultTerminal, Frame, Terminal, TerminalOptions, Viewport, backend::TestBackend};
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

use crate::analytics::model_stats::{ChartScope, UsageRow};
use crate::analytics::view::View;
use crate::analytics::{AnalyticsSnapshot, build_snapshot_view};
use crate::cache::models_cache::{PricingCatalog, refresh_remote_models};
use crate::config::app_config::Brand;
use crate::db::models::{AppData, ImportStats, InputOptions};
use crate::db::queries::load_app_data;
use crate::stats_output::{stats_csv, stats_json};
use crate::ui::export::{artifact_prefix, share_card_file_name};
use crate::ui::models::MAX_QUERY_LEN;
use crate::ui::models::{SearchState, render_models, render_providers};
use crate::ui::overview::render_overview;
use crate::ui::sessions::render_sessions;
use crate::ui::share::{ClipboardSink, ShareJob, SystemClipboard, perform_share};
use crate::ui::theme::Theme;
use crate::ui::widgets::common::{segment_span, truncate_label};
use crate::utils::formatting::format_price_summary;
use crate::utils::pricing::ZeroCostBehavior;
use crate::utils::time::{TimeRange, current_local_date};

const VIEWPORT_HEIGHT: u16 = 23;
/// The width share-card captures use, independent of the terminal's own width.
const CONTENT_WIDTH: u16 = 70;
/// The widest canvas the dashboard draws into. A wider terminal leaves the extra space
/// blank instead of stretching the divider, tables and stats apart.
const MAX_CONTENT_WIDTH: u16 = 110;
const STATUS_TTL: Duration = Duration::from_secs(3);
/// A copy result names a file the user may want to read or open, so it is not the 3-second
/// flash used for passing notices.
const SHARE_STATUS_TTL: Duration = Duration::from_secs(10);
const SHARE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const PAGE_JUMP: isize = 10;
const TICK_TIME_MS: u16 = 200;
/// Footer hints as key and action. Drawn in this order and dropped from the right when the
/// footer is too narrow, so a hint is never cut in half.
const FOOTER_HINTS: &[(&str, &str)] = &[
    ("tab", "pages"),
    ("t", "range"),
    ("f", "find"),
    ("s/^s", "share"),
    ("e", "export"),
    ("r/R", "reload"),
    ("q", "quit"),
];
/// What sits at the right end of the rule above the content.
const LOADED_LABEL: &str = "Loaded ";

#[derive(Clone, Debug)]
struct StatusMessage {
    text: String,
    expires_at: Option<Instant>,
}

enum HeaderSegment {
    Tab {
        label: &'static str,
        page: Page,
        active: bool,
    },
    Separator(&'static str),
    Range {
        label: &'static str,
        range: TimeRange,
        active: bool,
    },
}

impl HeaderSegment {
    fn tab(label: &'static str, page: Page, active: bool) -> Self {
        Self::Tab {
            label,
            page,
            active,
        }
    }

    fn range(label: &'static str, range: TimeRange, active: bool) -> Self {
        Self::Range {
            label,
            range,
            active,
        }
    }

    fn display_width(&self) -> usize {
        match self {
            Self::Tab { label, .. } | Self::Range { label, .. } => {
                UnicodeWidthStr::width(*label) + 2
            }
            Self::Separator(sep) => UnicodeWidthStr::width(*sep),
        }
    }
}

fn restore_terminal_state(fullscreen: bool) -> Result<()> {
    let mut first_err: Option<color_eyre::eyre::Report> = None;
    let mut record = |res: std::io::Result<()>| {
        if let Err(err) = res
            && first_err.is_none()
        {
            first_err = Some(err.into());
        }
    };
    record(crossterm::execute!(
        stdout(),
        crossterm::event::DisableMouseCapture,
        crossterm::cursor::Show
    ));
    if fullscreen {
        record(crossterm::execute!(
            stdout(),
            crossterm::terminal::LeaveAlternateScreen
        ));
    }
    record(crossterm::terminal::disable_raw_mode());
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Page {
    #[default]
    Overview,
    Models,
    Providers,
    Sessions,
}

impl Page {
    pub fn next(self) -> Self {
        match self {
            Self::Overview => Self::Models,
            Self::Models => Self::Providers,
            Self::Providers => Self::Sessions,
            Self::Sessions => Self::Overview,
        }
    }

    pub fn previous(self) -> Self {
        match self {
            Self::Overview => Self::Sessions,
            Self::Models => Self::Overview,
            Self::Providers => Self::Models,
            Self::Sessions => Self::Providers,
        }
    }

    /// Every page in tab order, so config validation offers the same names the tab bar
    /// shows instead of repeating them.
    pub const ALL: [Self; 4] = [
        Self::Overview,
        Self::Models,
        Self::Providers,
        Self::Sessions,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Models => "models",
            Self::Providers => "providers",
            Self::Sessions => "sessions",
        }
    }

    pub fn from_name(value: &str) -> Option<Self> {
        let lowered = value.to_ascii_lowercase();
        Self::ALL.into_iter().find(|page| page.name() == lowered)
    }

    pub fn names() -> Vec<&'static str> {
        Self::ALL.into_iter().map(Self::name).collect()
    }

    /// Whether the time range applies here. The overview is the whole picture by design:
    /// it always shows all time, so it offers no range selector and ignores the range keys.
    /// The list pages are the ones you narrow down.
    pub fn uses_range(self) -> bool {
        !self.range_options().is_empty()
    }

    /// The ranges this page offers. Models and Providers aggregate usage, so a
    /// single-day window adds little there; Sessions keeps Today.
    fn range_options(self) -> &'static [TimeRange] {
        const WITHOUT_TODAY: [TimeRange; 3] =
            [TimeRange::All, TimeRange::Last7Days, TimeRange::Last30Days];
        match self {
            Self::Overview => &[],
            Self::Models | Self::Providers => &WITHOUT_TODAY,
            Self::Sessions => &TimeRange::ALL,
        }
    }

    /// A range chosen elsewhere, made valid here: Today becomes Last 7 days on the
    /// pages that do not offer it.
    fn normalize_range(self, range: TimeRange) -> TimeRange {
        if self.range_options().contains(&range) {
            range
        } else if self.uses_range() {
            TimeRange::Last7Days
        } else {
            TimeRange::All
        }
    }
}

/// Whether the first database load has landed. The shell paints immediately in
/// `Loading`; only `Ready` draws data, and `Failed` names the error with a retry.
#[derive(Clone, Debug)]
enum StartupState {
    Loading,
    Ready,
    Failed(String),
}

/// The exact inputs a snapshot was built from: range, day, view and pricing behavior.
/// Same key, same snapshot — the builder is pure over these.
type SnapshotKey = (TimeRange, NaiveDate, View, ZeroCostBehavior);

pub struct App {
    pub data: AppData,
    pub pricing: PricingCatalog,
    pub snapshot: AnalyticsSnapshot,
    /// Snapshots by the exact inputs that built them: revisiting a range is a lookup,
    /// not a rebuild. Cleared whenever the data or pricing changes, and keyed by day
    /// so a midnight rollover rebuilds once.
    snapshot_cache: HashMap<SnapshotKey, AnalyticsSnapshot>,
    pub page: Page,
    pub range: TimeRange,
    pub theme: Theme,
    pub zero_cost_behavior: ZeroCostBehavior,
    pub view: View,
    brand: Brand,
    /// `Loading` until the first database read lands, `Failed` with the error when it
    /// does not. Only `Ready` draws data.
    startup: StartupState,
    reload_every: Option<Duration>,
    pub should_quit: bool,
    status_message: Option<StatusMessage>,
    pub focused_index: usize,
    pub chart_scope: ChartScope,
    input_options: InputOptions,
    last_read: DateTime<Local>,
    pub search: Option<SearchState>,
    pricing_updates: mpsc::UnboundedReceiver<Result<PricingCatalog>>,
    clipboard_sender: mpsc::UnboundedSender<String>,
    clipboard_updates: mpsc::UnboundedReceiver<String>,
    copy_in_progress: bool,
    reload_sender: mpsc::UnboundedSender<crate::db::errors::Result<AppData>>,
    reload_updates: mpsc::UnboundedReceiver<crate::db::errors::Result<AppData>>,
    reload_in_flight: bool,
    fullscreen: bool,
    last_render_area: Cell<Rect>,
}

impl App {
    #[allow(clippy::too_many_arguments)] // a constructor wiring independent collaborators
    pub fn new(
        data: AppData,
        pricing: PricingCatalog,
        theme: Theme,
        zero_cost_behavior: ZeroCostBehavior,
        input_options: InputOptions,
        page: Page,
        range: TimeRange,
        view: View,
        brand: Brand,
        reload_every: Option<Duration>,
    ) -> Self {
        // The overview is always all time; the chosen range applies to the list pages.
        let initial_range = if page.uses_range() {
            page.normalize_range(range)
        } else {
            TimeRange::All
        };
        let initial_key = (
            initial_range,
            current_local_date(),
            view.clone(),
            zero_cost_behavior,
        );
        let snapshot = build_snapshot_view(
            &data,
            &pricing,
            initial_range,
            zero_cost_behavior,
            view.clone(),
        );
        let snapshot_cache = HashMap::from([(initial_key, snapshot.clone())]);
        let (sender, receiver) = mpsc::unbounded_channel();
        let (clipboard_sender, clipboard_updates) = mpsc::unbounded_channel();
        let (reload_sender, reload_updates) = mpsc::unbounded_channel();
        if pricing.refresh_needed {
            let cache_path = pricing.cache_path.clone();
            tokio::spawn(refresh_remote_models(cache_path, sender));
        }

        let mut app = Self {
            data,
            pricing,
            snapshot,
            snapshot_cache,
            page,
            // Overview keeps the chosen range for the pages that use it; a list page
            // stores the range it actually opens on.
            range: if page.uses_range() {
                initial_range
            } else {
                range
            },
            theme,
            zero_cost_behavior,
            view,
            brand,
            reload_every,
            should_quit: false,
            status_message: None,
            focused_index: 0,
            chart_scope: ChartScope::default(),
            input_options,
            last_read: Local::now(),
            search: None,
            pricing_updates: receiver,
            clipboard_sender,
            clipboard_updates,
            copy_in_progress: false,
            reload_sender,
            reload_updates,
            reload_in_flight: false,
            fullscreen: false,
            last_render_area: Cell::new(Rect::new(0, 0, CONTENT_WIDTH, VIEWPORT_HEIGHT)),
            startup: StartupState::Ready,
        };

        let notices = [
            app.data.import_stats.summary(),
            app.pricing.load_notice.clone(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        if !notices.is_empty() {
            app.set_status(notices.join(" | "));
        }

        app
    }

    /// The shell before the first database read lands: empty data, an empty-based
    /// snapshot, and `Loading` on screen. Does no IO itself, so tests construct it
    /// freely; the caller kicks the background read with [`App::begin_initial_load`].
    pub fn loading(
        pricing: PricingCatalog,
        theme: Theme,
        zero_cost_behavior: ZeroCostBehavior,
        input_options: InputOptions,
        page: Page,
        range: TimeRange,
        view: View,
        brand: Brand,
        reload_every: Option<Duration>,
    ) -> Self {
        let mut app = Self::new(
            AppData {
                events: Vec::new(),
                messages: Vec::new(),
                session_records: Vec::new(),
                import_stats: ImportStats::default(),
            },
            pricing,
            theme,
            zero_cost_behavior,
            input_options,
            page,
            range,
            view,
            brand,
            reload_every,
        );
        app.startup = StartupState::Loading;
        app
    }

    /// Starts the first database read in the background, like `R` does for later
    /// reloads. A tick or key that lands while it runs is skipped or reported by the
    /// existing reload machinery.
    pub fn begin_initial_load(&mut self) {
        self.start_reload();
    }

    /// Runs the dashboard in alternate-screen fullscreen mode instead of an inline viewport.
    pub fn with_fullscreen(mut self, fullscreen: bool) -> Self {
        self.fullscreen = fullscreen;
        self
    }

    pub async fn run(mut self) -> Result<()> {
        let viewport = if self.fullscreen {
            Viewport::Fullscreen
        } else {
            Viewport::Inline(VIEWPORT_HEIGHT)
        };
        let mut terminal = Self::init_with_options(TerminalOptions { viewport }, self.fullscreen)?;
        let app_result = self.run_loop(&mut terminal).await;
        let restore_result = Self::restore(&mut terminal, self.fullscreen);
        self.wait_for_pending_share().await;
        restore_result?;
        app_result
    }

    /// 为什么 ratatui::restore 的 panic hook 默认行为有个 LeaveAlternateScreen ……
    fn init_with_options(options: TerminalOptions, fullscreen: bool) -> Result<DefaultTerminal> {
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            eprintln!("\r\n");
            if let Err(err) = restore_terminal_state(fullscreen) {
                eprintln!("Failed to restore terminal state: {err}");
            }
            hook(info);
        }));
        crossterm::terminal::enable_raw_mode()?;
        if fullscreen
            && let Err(err) =
                crossterm::execute!(stdout(), crossterm::terminal::EnterAlternateScreen)
        {
            let _ = restore_terminal_state(false);
            return Err(err.into());
        }
        if let Err(err) = crossterm::execute!(stdout(), crossterm::event::EnableMouseCapture) {
            let _ = restore_terminal_state(fullscreen);
            return Err(err.into());
        }
        let backend = CrosstermBackend::new(stdout());
        match Terminal::with_options(backend, options) {
            Ok(terminal) => Ok(terminal),
            Err(err) => {
                let _ = restore_terminal_state(fullscreen);
                Err(err.into())
            }
        }
    }

    /// 默认的 ratatui::restore 在 Inline Viewport 下有错误的行为，
    /// 此处重置终端以确保光标和输入状态正确恢复
    fn restore(terminal: &mut DefaultTerminal, fullscreen: bool) -> Result<()> {
        let clear_res = if fullscreen { Ok(()) } else { terminal.clear() };
        let cursor_res = terminal.show_cursor();
        let state_res = restore_terminal_state(fullscreen);
        clear_res?;
        cursor_res?;
        state_res?;
        Ok(())
    }

    async fn run_loop(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        let mut event_stream = EventStream::new();
        let mut tick = tokio::time::interval(Duration::from_millis(TICK_TIME_MS as _));
        // The first reload happens one full interval after startup, not at once: the
        // data was just loaded, and an immediate reload would only flash the footer.
        let mut reload_tick = self
            .reload_every
            .map(|every| tokio::time::interval_at(tokio::time::Instant::now() + every, every));
        let mut dirty = true;
        let mut last_day = current_local_date();

        while !self.should_quit {
            if self.clear_expired_status() {
                dirty = true;
            }
            if self.handle_day_rollover(&mut last_day, current_local_date()) {
                dirty = true;
            }
            if dirty {
                terminal.draw(|frame| self.render(frame))?;
                dirty = false;
            }

            tokio::select! {
                Some(event) = event_stream.next() => {
                    let event = event?;
                    if self.handle_event(event) {
                        dirty = true;
                    }
                }
                Some(pricing) = self.pricing_updates.recv() => {
                    if self.handle_pricing_update(pricing) {
                        dirty = true;
                    }
                }
                Some(update) = self.clipboard_updates.recv() => {
                    self.copy_in_progress = false;
                    // The result names a file, so give it longer than a passing notice.
                    self.set_status_for(update, SHARE_STATUS_TTL);
                    dirty = true;
                }
                Some(result) = self.reload_updates.recv() => {
                    self.finish_background_reload(result);
                    dirty = true;
                }
                _ = async {
                    match reload_tick.as_mut() {
                        Some(timer) => {
                            timer.tick().await;
                        }
                        // No interval configured: this branch never fires and costs nothing.
                        None => std::future::pending().await,
                    }
                } => {
                    self.auto_reload();
                    dirty = true;
                }
                _ = tick.tick() => {}
            }
        }
        Ok(())
    }

    fn handle_pricing_update(&mut self, pricing: Result<PricingCatalog>) -> bool {
        match pricing {
            Ok(pricing) => {
                self.pricing = pricing;
                // New prices invalidate every cached range.
                self.snapshot_cache.clear();
                if matches!(self.startup, StartupState::Ready) {
                    self.recompute();
                    self.set_status("Pricing cache refreshed from models.dev");
                    true
                } else {
                    false
                }
            }
            Err(_) => {
                if matches!(self.startup, StartupState::Ready) {
                    self.set_status(format!(
                        "Failed to refresh cache from models.dev; {}",
                        self.pricing.refresh_failure_hint()
                    ));
                    true
                } else {
                    false
                }
            }
        }
    }

    fn handle_day_rollover(&mut self, last_day: &mut NaiveDate, today: NaiveDate) -> bool {
        if today == *last_day {
            return false;
        }
        *last_day = today;
        if matches!(self.startup, StartupState::Ready) {
            self.recompute_at(today);
        }
        true
    }

    async fn wait_for_pending_share(&mut self) {
        if !self.copy_in_progress {
            return;
        }
        let deadline = tokio::time::Instant::now() + SHARE_SHUTDOWN_TIMEOUT;
        while self.copy_in_progress {
            match tokio::time::timeout_at(deadline, self.clipboard_updates.recv()).await {
                Ok(Some(_)) => self.copy_in_progress = false,
                Ok(None) | Err(_) => {
                    self.copy_in_progress = false;
                    break;
                }
            }
        }
    }

    fn recompute(&mut self) {
        self.recompute_at(current_local_date());
    }

    fn recompute_at(&mut self, today: NaiveDate) {
        self.snapshot = self.cached_snapshot(self.effective_range(), today).clone();
    }

    /// The snapshot for `range`, built once and then served from the cache: range and
    /// page navigation revisit the same few keys instead of re-aggregating.
    fn cached_snapshot(&mut self, range: TimeRange, today: NaiveDate) -> &AnalyticsSnapshot {
        let key: SnapshotKey = (range, today, self.view.clone(), self.zero_cost_behavior);
        if !self.snapshot_cache.contains_key(&key) {
            let snapshot = build_snapshot_view(
                &self.data,
                &self.pricing,
                range,
                self.zero_cost_behavior,
                self.view.clone(),
            );
            self.snapshot_cache.insert(key.clone(), snapshot);
        }
        self.snapshot_cache
            .get(&key)
            .expect("snapshot just built for its key")
    }

    /// The range the current page is drawn with. The overview ignores the selection and is
    /// always all time; every other page uses what the user picked.
    fn effective_range(&self) -> TimeRange {
        if self.page.uses_range() {
            self.range
        } else {
            TimeRange::All
        }
    }

    #[cfg(test)]
    pub fn snapshot_cache_len(&self) -> usize {
        self.snapshot_cache.len()
    }

    /// Moves to a page, rebuilding when that page changes which range applies, and keeping
    /// the range the user picked for the pages that use it.
    fn set_page(&mut self, page: Page) {
        let before = self.effective_range();
        self.page = page;
        // The overview remembers the range for the list pages, so only a list page's
        // own choices are enforced when entering it.
        if page.uses_range() {
            self.range = page.normalize_range(self.range);
        }
        self.search = None;
        self.focused_index = 0;
        if self.effective_range() != before {
            self.recompute();
        }
    }

    /// The next range this page offers, wrapping at the end.
    fn next_range(&self) -> TimeRange {
        let ranges = self.page.range_options();
        match ranges.iter().position(|range| *range == self.range) {
            Some(index) => ranges[(index + 1) % ranges.len()],
            None => ranges[0],
        }
    }

    /// Reloads without freezing the interface: the database read runs on a blocking
    /// thread and the result lands through the same channel the loop already polls.
    /// A reload that is still running is never started twice. Without a runtime
    /// (tests), the read runs inline instead of panicking on the missing reactor.
    fn start_reload(&mut self) {
        if self.reload_in_flight {
            self.set_status("Reload already in progress ...");
            return;
        }

        self.reload_in_flight = true;
        self.set_status("Reloading usage data from disk ...");

        let sender = self.reload_sender.clone();
        let input_options = self.input_options.clone();
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::spawn_blocking(move || {
                let _ = sender.send(load_app_data(&input_options));
            });
        } else {
            let _ = sender.send(load_app_data(&input_options));
        }
    }

    /// The `reload_every` timer's reload: the same background read as `R`, so the
    /// interface never freezes. A tick that lands while a read is still running is
    /// skipped quietly; the next tick catches up.
    fn auto_reload(&mut self) {
        if !self.reload_in_flight {
            self.start_reload();
        }
    }

    /// Applies a background reload's result and marks the reload done. The event loop
    /// calls this; tests drive it directly with what `start_reload` queued.
    fn finish_background_reload(&mut self, result: crate::db::errors::Result<AppData>) {
        self.reload_in_flight = false;
        self.apply_reload(result);
    }

    /// Swaps in freshly loaded data, or reports the failure and keeps what is on screen.
    /// Split from [`App::reload`] so the failure path is testable without depending on
    /// which database files happen to exist on the machine running the tests.
    fn apply_reload(&mut self, result: crate::db::errors::Result<AppData>) {
        match result {
            Ok(data) => self.finish_reload(data),
            Err(err) => {
                // Nothing was ever on screen: the failure is the screen, with a retry.
                // Later failures keep the old snapshot and flash the footer, as before.
                if !matches!(self.startup, StartupState::Ready) {
                    self.startup = StartupState::Failed(format!("{err:#}"));
                }
                self.set_status(format!("Reload failed: {err:#}"));
            }
        }
    }

    fn finish_reload(&mut self, data: AppData) {
        self.data = data;
        self.startup = StartupState::Ready;
        // New data invalidates every cached range.
        self.snapshot_cache.clear();
        self.recompute();
        // The old focus may point past the rows that just landed; clamp it so the
        // detail pane still describes a row instead of reading as no activity.
        let rows = match self.page {
            Page::Models => self.snapshot.models.len(),
            Page::Providers => self.snapshot.providers.len(),
            Page::Sessions => self.snapshot.sessions.len(),
            Page::Overview => 0,
        };
        self.focused_index = self.focused_index.min(rows.saturating_sub(1));
        self.refresh_search();
        self.last_read = Local::now();
        self.set_status("Reloaded usage data from disk");
    }

    fn render(&self, frame: &mut Frame<'_>) {
        let theme = &self.theme;
        let area = frame.area();
        self.last_render_area.set(area);
        let area = Rect {
            width: area.width.min(MAX_CONTENT_WIDTH),
            ..area
        };
        let vertical = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
        ]);

        let [divider, header, spacer, body, footer] = vertical.areas(area);
        let [header, body, footer] = [header, body, footer]
            .map(|area| Block::new().padding(Padding::horizontal(1)).inner(area));

        frame.render_widget(
            ratatui::widgets::Paragraph::new(self.divider_line(divider.width, theme)),
            divider,
        );

        self.render_header(frame, header, theme);
        frame.render_widget(ratatui::widgets::Paragraph::new(""), spacer);

        match &self.startup {
            StartupState::Ready => match self.page {
                Page::Overview => {
                    render_overview(frame, body, &self.snapshot, &self.brand, theme);
                }
                Page::Models => render_models(
                    frame,
                    body,
                    &self.snapshot,
                    self.focused_index,
                    self.search.as_ref(),
                    self.view.project.as_deref(),
                    self.chart_scope,
                    theme,
                ),
                Page::Providers => render_providers(
                    frame,
                    body,
                    &self.snapshot,
                    self.focused_index,
                    self.search.as_ref(),
                    self.view.project.as_deref(),
                    self.chart_scope,
                    theme,
                ),
                Page::Sessions => render_sessions(
                    frame,
                    body,
                    &self.snapshot.sessions,
                    self.focused_index,
                    self.search.as_ref(),
                    self.view.project.as_deref(),
                    theme,
                ),
            },
            StartupState::Loading => Self::render_notice(
                frame,
                body,
                "Loading usage data…",
                &self.loading_source_note(),
                "q quit",
                theme,
            ),
            StartupState::Failed(err) => Self::render_notice(
                frame,
                body,
                "Failed to load usage data",
                err,
                "R retry · q quit",
                theme,
            ),
        }

        self.render_footer(frame, footer, theme);
    }

    /// The startup body: a title, wrapped detail lines, and the keys that work. The shell
    /// chrome around it is the app's, so loading and failure read as app states.
    fn render_notice(
        frame: &mut Frame<'_>,
        area: ratatui::layout::Rect,
        title: &str,
        detail: &str,
        hint: &str,
        theme: &Theme,
    ) {
        let mut lines = vec![ratatui::text::Line::from(ratatui::text::Span::styled(
            title.to_string(),
            ratatui::style::Style::default().fg(theme.foreground),
        ))];
        for line in detail.split('\n') {
            lines.push(ratatui::text::Line::from(ratatui::text::Span::styled(
                line.to_string(),
                theme.muted_style(),
            )));
        }
        lines.push(ratatui::text::Line::from(ratatui::text::Span::styled(
            hint.to_string(),
            theme.muted_style(),
        )));
        let body = ratatui::text::Text::from(lines);
        frame.render_widget(
            ratatui::widgets::Paragraph::new(body).wrap(Wrap { trim: false }),
            area,
        );
    }

    /// Where the first read looks: the named database, or auto-discovery.
    fn loading_source_note(&self) -> String {
        match self.input_options.database_path.as_ref() {
            Some(path) => format!("reading {}", path.display()),
            None => "reading auto-discovery".to_string(),
        }
    }

    fn header_segments(&self, width: u16) -> Vec<HeaderSegment> {
        let mut segments = vec![
            HeaderSegment::tab("Overview", Page::Overview, self.page == Page::Overview),
            HeaderSegment::tab("Models", Page::Models, self.page == Page::Models),
            HeaderSegment::tab("Providers", Page::Providers, self.page == Page::Providers),
            HeaderSegment::tab("Sessions", Page::Sessions, self.page == Page::Sessions),
        ];
        // The overview is all time, so it shows no range selector to click through. The
        // strip lists the ranges the page offers, and is only drawn in full when it fits:
        // a narrow terminal falls back to the active range on its own, because a clipped
        // label reads as a missing range. A separator keeps the active tab and active
        // range pill visually distinct when both sit side by side.
        if self.page.uses_range() {
            const SEPARATOR_WIDTH: usize = 3;
            let ranges = self.page.range_options();
            let used: usize = segments.iter().map(HeaderSegment::display_width).sum();
            // `segment_span` renders one space either side of the label.
            let needed: usize = ranges
                .iter()
                .map(|range| UnicodeWidthStr::width(range.short_label()) + 2)
                .sum();
            let active_needed = UnicodeWidthStr::width(self.range.short_label()) + 2;

            if used + SEPARATOR_WIDTH + needed <= width as usize {
                segments.push(HeaderSegment::Separator(" │ "));
                for &range in ranges {
                    segments.push(HeaderSegment::range(
                        range.short_label(),
                        range,
                        self.range == range,
                    ));
                }
            } else if ranges.contains(&self.range) {
                if used + SEPARATOR_WIDTH + active_needed <= width as usize {
                    segments.push(HeaderSegment::Separator(" │ "));
                    segments.push(HeaderSegment::range(
                        self.range.short_label(),
                        self.range,
                        true,
                    ));
                } else if used + 1 + active_needed <= width as usize {
                    segments.push(HeaderSegment::Separator(" "));
                    segments.push(HeaderSegment::range(
                        self.range.short_label(),
                        self.range,
                        true,
                    ));
                }
            }
        }
        segments
    }

    fn render_header(&self, frame: &mut Frame<'_>, area: ratatui::layout::Rect, theme: &Theme) {
        let spans = self
            .header_segments(area.width)
            .into_iter()
            .map(|segment| match segment {
                HeaderSegment::Tab { label, active, .. }
                | HeaderSegment::Range { label, active, .. } => segment_span(label, active, theme),
                HeaderSegment::Separator(sep) => {
                    ratatui::text::Span::styled(sep, theme.muted_style())
                }
            })
            .collect::<Vec<_>>();

        frame.render_widget(
            ratatui::widgets::Paragraph::new(ratatui::text::Line::from(spans)),
            area,
        );
    }

    fn render_footer(&self, frame: &mut Frame<'_>, area: ratatui::layout::Rect, theme: &Theme) {
        let line = match &self.status_message {
            Some(status) => ratatui::text::Line::from(ratatui::text::Span::styled(
                truncate_label(&status.text, area.width as usize),
                theme.muted_style(),
            )),
            None => footer_hints(area.width, theme),
        };

        frame.render_widget(ratatui::widgets::Paragraph::new(line), area);
    }

    /// The rule under the title, with when the data was last read at its right end. Keeping
    /// the timestamp here leaves the footer free for hints and status, and it never has to
    /// be shortened to make room for them.
    fn divider_line(&self, width: u16, theme: &Theme) -> ratatui::text::Line<'static> {
        let mut stamp = String::new();
        if let Some(filter) = self.view.label() {
            stamp.push_str(filter.as_str());
            stamp.push_str("  ");
        }
        stamp.push_str(&format!(
            "{LOADED_LABEL}{}",
            self.last_read.format("%H:%M:%S")
        ));
        let stamp_width = UnicodeWidthStr::width(stamp.as_str()) + 2;
        let rule_width = (width as usize).saturating_sub(stamp_width);

        ratatui::text::Line::from(vec![
            ratatui::text::Span::styled("─".repeat(rule_width), theme.muted_style()),
            ratatui::text::Span::styled(format!("  {stamp}"), theme.muted_style()),
        ])
    }

    fn handle_event(&mut self, event: Event) -> bool {
        match event {
            Event::Resize(_, _) => true,
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                self.handle_key(key);
                true
            }
            Event::Mouse(mouse) => self.handle_mouse(mouse, self.last_render_area.get()),
            _ => false,
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent, frame_area: Rect) -> bool {
        if !matches!(self.startup, StartupState::Ready) || self.search.is_some() {
            return false;
        }
        match mouse.kind {
            MouseEventKind::ScrollDown => {
                if matches!(self.page, Page::Models | Page::Providers | Page::Sessions) {
                    self.move_focus_clamped(1);
                    true
                } else {
                    false
                }
            }
            MouseEventKind::ScrollUp => {
                if matches!(self.page, Page::Models | Page::Providers | Page::Sessions) {
                    self.move_focus_clamped(-1);
                    true
                } else {
                    false
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let area = Rect {
                    width: frame_area.width.min(MAX_CONTENT_WIDTH),
                    ..frame_area
                };
                if area.height < 2 {
                    return false;
                }
                let header = Rect {
                    x: area.x.saturating_add(1),
                    y: area.y.saturating_add(1),
                    width: area.width.saturating_sub(2),
                    height: 1,
                };
                if mouse.row != header.y {
                    return false;
                }
                let mut cursor = header.x as usize;
                for segment in self.header_segments(header.width) {
                    let width = segment.display_width();
                    let col = mouse.column as usize;
                    if col >= cursor && col < cursor + width {
                        match segment {
                            HeaderSegment::Tab { page, .. } => {
                                self.set_page(page);
                                return true;
                            }
                            HeaderSegment::Range { range, .. } => {
                                self.range = range;
                                self.focused_index = 0;
                                self.search = None;
                                self.recompute();
                                return true;
                            }
                            HeaderSegment::Separator(_) => return false,
                        }
                    }
                    cursor += width;
                }
                false
            }
            _ => false,
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        // Before the first load lands only quitting and retrying mean anything:
        // range keys, find, share and export would act on an empty snapshot.
        if !matches!(self.startup, StartupState::Ready) {
            match key.code {
                KeyCode::Char('q') => self.should_quit = true,
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.should_quit = true;
                }
                KeyCode::Char('r') | KeyCode::Char('R') => self.begin_initial_load(),
                _ => {}
            }
            return;
        }

        if let Some(ref mut search) = self.search {
            match key.code {
                KeyCode::Esc => self.search = None,
                KeyCode::Enter => {
                    if let Some(&real_idx) = search.filtered_indices.get(search.selected)
                        && !matches!(self.page, Page::Overview)
                    {
                        self.focused_index = real_idx;
                    }
                    self.search = None;
                }
                KeyCode::Backspace if !search.query.is_empty() => {
                    search.query.pop();
                    self.update_search_filter();
                }
                KeyCode::Down if !search.filtered_indices.is_empty() => {
                    let total = search.filtered_indices.len();
                    if search.selected + 1 >= total {
                        search.selected = 0;
                        search.scroll_offset = 0;
                    } else {
                        search.selected += 1;
                        if search.selected >= search.scroll_offset + 5 {
                            search.scroll_offset = search.selected.saturating_sub(4);
                        }
                    }
                }
                KeyCode::Up if !search.filtered_indices.is_empty() => {
                    if search.selected == 0 {
                        let total = search.filtered_indices.len();
                        search.selected = total.saturating_sub(1);
                        search.scroll_offset = search.selected.saturating_sub(4);
                    } else {
                        search.selected -= 1;
                        if search.selected < search.scroll_offset {
                            search.scroll_offset = search.selected;
                        }
                    }
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.should_quit = true;
                }
                KeyCode::Char(value)
                    if !value.is_control()
                        && !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT)
                        && search.query.len() + value.len_utf8() <= MAX_QUERY_LEN =>
                {
                    search.query.push(value);
                    self.update_search_filter();
                }
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                let next = self.page.next();
                self.set_page(next);
            }
            KeyCode::Left | KeyCode::Char('h') => {
                let previous = self.page.previous();
                self.set_page(previous);
            }
            KeyCode::Down | KeyCode::Char('j') => self.advance_focus(1),
            KeyCode::Up | KeyCode::Char('k') => self.advance_focus(-1),
            KeyCode::PageDown => self.move_focus_clamped(PAGE_JUMP),
            KeyCode::PageUp => self.move_focus_clamped(-PAGE_JUMP),
            KeyCode::Home | KeyCode::Char('g') => self.focus_start(),
            KeyCode::End | KeyCode::Char('G') => self.focus_end(),
            // The overview shows all time, so it has no range to cycle or set.
            KeyCode::Char('t') if self.page.uses_range() => {
                self.range = self.next_range();
                self.focused_index = 0;
                self.search = None;
                self.recompute();
            }
            // Cycling lives on 't', so both cases of 'r' mean the same thing.
            KeyCode::Char('r') | KeyCode::Char('R') => self.start_reload(),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.should_quit = true;
            }
            KeyCode::Char('c')
                if matches!(self.page, Page::Models | Page::Providers) =>
            {
                self.chart_scope = self.chart_scope.toggle();
            }
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.copy_current_page();
            }
            // Some terminals take Ctrl+S as XOFF and never deliver it, so the same action
            // is on plain 's' as well.
            KeyCode::Char('s') => self.copy_current_page(),
            KeyCode::Char('f') | KeyCode::Char('/')
                if matches!(self.page, Page::Models | Page::Providers | Page::Sessions) =>
            {
                self.enter_search();
            }
            KeyCode::Char('e') => self.export_current_view(),
            KeyCode::Char(value) if self.page.uses_range() => {
                // Digits pick a position in the strip, so a page with three ranges
                // answers to 1-3 and Sessions still has 1-4.
                if let Some(range) = value
                    .to_digit(10)
                    .and_then(|digit| digit.checked_sub(1))
                    .and_then(|index| self.page.range_options().get(index as usize))
                    .copied()
                {
                    self.range = range;
                    self.focused_index = 0;
                    self.search = None;
                    self.recompute();
                }
            }
            _ => {}
        }
    }

    fn current_list_len(&self) -> Option<usize> {
        match self.page {
            Page::Models => Some(self.snapshot.models.len()),
            Page::Providers => Some(self.snapshot.providers.len()),
            Page::Sessions => Some(self.snapshot.sessions.len()),
            Page::Overview => None,
        }
    }

    fn advance_focus(&mut self, delta: isize) {
        let Some(total) = self.current_list_len() else {
            return;
        };
        if total == 0 {
            return;
        }
        let next = (self.focused_index as isize + delta).rem_euclid(total as isize) as usize;
        self.focused_index = next;
    }

    fn move_focus_clamped(&mut self, delta: isize) {
        let Some(total) = self.current_list_len() else {
            return;
        };
        if total == 0 {
            return;
        }
        let max_index = (total - 1) as isize;
        self.focused_index = (self.focused_index as isize + delta).clamp(0, max_index) as usize;
    }

    fn focus_start(&mut self) {
        if self.current_list_len().is_some() {
            self.focused_index = 0;
        }
    }

    fn focus_end(&mut self) {
        if let Some(total) = self.current_list_len() {
            self.focused_index = total.saturating_sub(1);
        }
    }

    fn enter_search(&mut self) {
        let ids = match self.page {
            Page::Models => self
                .snapshot
                .models
                .iter()
                .map(|row| row.id.clone())
                .collect::<Vec<_>>(),
            Page::Providers => self
                .snapshot
                .providers
                .iter()
                .map(|row| row.id.clone())
                .collect::<Vec<_>>(),
            Page::Sessions => self
                .snapshot
                .sessions
                .iter()
                .map(|row| row.title.clone())
                .collect::<Vec<_>>(),
            Page::Overview => return,
        };
        self.search = Some(SearchState::new(ids, self.focused_index));
    }

    fn update_search_filter(&mut self) {
        if let Some(search) = self.search.as_mut() {
            search.update_filter();
        }
    }

    /// Rebuilds the open find over the rows that just landed, keeping the query: the
    /// old result indices and haystacks describe data that has been replaced.
    fn refresh_search(&mut self) {
        let Some(search) = self.search.as_ref() else {
            return;
        };
        let query = search.query.clone();
        let selected = search.selected;
        self.enter_search();
        if let Some(search) = self.search.as_mut() {
            search.query = query;
            search.update_filter();
            search.selected = selected.min(search.filtered_indices.len().saturating_sub(1));
            search.scroll_offset = search.selected.saturating_sub(4);
        }
    }

    fn set_status(&mut self, text: impl Into<String>) {
        self.set_status_for(text, STATUS_TTL);
    }

    /// A status that stays long enough to read, for results that name a file.
    fn set_status_for(&mut self, text: impl Into<String>, ttl: Duration) {
        self.status_message = Some(StatusMessage {
            text: text.into(),
            expires_at: Some(Instant::now() + ttl),
        });
    }

    fn clear_expired_status(&mut self) -> bool {
        if self
            .status_message
            .as_ref()
            .and_then(|status| status.expires_at)
            .is_some_and(|expires_at| Instant::now() >= expires_at)
        {
            self.status_message = None;
            true
        } else {
            false
        }
    }

    fn capture_current_page_buffer(&self) -> Result<ratatui::buffer::Buffer> {
        let backend = TestBackend::new(CONTENT_WIDTH, VIEWPORT_HEIGHT);
        let mut terminal = Terminal::new(backend)?;
        let frame = terminal.draw(|frame| self.render(frame))?;
        Ok(frame.buffer.clone())
    }

    /// Writes what is on screen — overview, model rows, provider rows and the heatmap
    /// window, for the selected range — to timestamped CSV and JSON files in the export
    /// directory, reusing the `stats` command's serializers so the two can never disagree.
    /// A failed write keeps the dashboard as it is and reports the failure.
    fn export_current_view(&mut self) {
        let dir = default_export_dir();
        self.export_current_view_to(&dir);
    }

    fn export_current_view_to(&mut self, dir: &std::path::Path) {
        let timestamp = chrono::Local::now().timestamp();
        if let Err(err) = std::fs::create_dir_all(dir) {
            self.set_status(format!("Export failed for {}: {err}", dir.display()));
            return;
        }
        let mut written = Vec::new();
        for (filename, content) in
            export_documents(&self.snapshot, self.effective_range(), timestamp)
        {
            let path = dir.join(&filename);
            match std::fs::write(&path, content) {
                Ok(()) => written.push(path.display().to_string()),
                Err(err) => {
                    self.set_status(format!("Export failed for {}: {err}", path.display()));
                    return;
                }
            }
        }
        self.set_status(format!("Exported {}", written.join(", ")));
    }

    fn copy_current_page(&mut self) {
        if self.copy_in_progress {
            self.set_status("Still rendering share card in background, please wait ...");
            return;
        }

        let job = match self.prepare_share_job() {
            Ok(job) => job,
            Err(err) => {
                self.set_status(format!("Copy failed: {err}"));
                return;
            }
        };

        self.copy_in_progress = true;
        self.set_status_for("Rendering share card in background ...", SHARE_STATUS_TTL);

        let sender = self.clipboard_sender.clone();
        tokio::task::spawn_blocking(move || {
            let outcome = perform_share(job, || {
                SystemClipboard::open().map(|sink| Box::new(sink) as Box<dyn ClipboardSink>)
            });
            // The message names what the paste will produce and where the PNG went.
            let _ = sender.send(outcome.message());
        });
    }

    /// Captures the page as it is on screen, plus where its PNG belongs, so the rendering
    /// thread touches only its own copy.
    fn prepare_share_job(&self) -> Result<ShareJob> {
        let timestamp = chrono::Local::now().timestamp();
        Ok(ShareJob {
            buffer: self.capture_current_page_buffer()?,
            theme: self.theme.clone(),
            summary: self.current_page_summary(),
            png_path: default_export_dir().join(share_card_file_name(
                self.effective_range(),
                timestamp,
            )),
        })
    }

    fn current_page_summary(&self) -> String {
        match self.page {
            Page::Overview => format!(
                "{} {}\nTokens: {}\nCost: {}\nSessions: {}\nMessages: {}\nPrompts: {}",
                self.brand.tagline.as_deref().unwrap_or("oc-stats"),
                self.effective_range().label(),
                self.snapshot.overview.total_tokens,
                format_price_summary(&self.snapshot.overview.total_cost),
                self.snapshot.overview.sessions,
                self.snapshot.overview.messages,
                self.snapshot.overview.prompts,
            ),
            Page::Models => summary_lines(&self.snapshot.models),
            Page::Providers => summary_lines(&self.snapshot.providers),
            Page::Sessions => self
                .snapshot
                .sessions
                .iter()
                .take(8)
                .map(|row| {
                    format!(
                        "{}: {} tokens ({})",
                        row.title,
                        row.total_tokens,
                        format_price_summary(&row.cost),
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

/// The hint row: each key in the foreground colour and its action muted, separated by dots.
/// Hints that do not fit are dropped rather than clipped.
fn footer_hints(width: u16, theme: &Theme) -> ratatui::text::Line<'static> {
    use ratatui::style::Style;
    use ratatui::text::Span;

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;

    for (index, (key, action)) in FOOTER_HINTS.iter().enumerate() {
        let separator = if index == 0 { "" } else { " · " };
        let segment_width =
            separator.chars().count() + key.chars().count() + 1 + action.chars().count();
        if used + segment_width > width as usize {
            break;
        }
        used += segment_width;

        if !separator.is_empty() {
            spans.push(Span::styled(separator.to_string(), theme.muted_style()));
        }
        spans.push(Span::styled(
            (*key).to_string(),
            Style::default().fg(theme.foreground),
        ));
        spans.push(Span::styled(format!(" {action}"), theme.muted_style()));
    }

    ratatui::text::Line::from(spans)
}

fn summary_lines(rows: &[UsageRow]) -> String {
    rows.iter()
        .take(8)
        .map(|row| {
            format!(
                "{}: {} tokens ({:.2}%)",
                row.id, row.total_tokens, row.percentage
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The files [`App::export_current_view`] writes: `(filename, content)` pairs with
/// timestamped names, kept pure so tests can assert on the content without touching disk.
fn export_documents(
    snapshot: &AnalyticsSnapshot,
    range: TimeRange,
    timestamp: i64,
) -> Vec<(String, String)> {
    let prefix = artifact_prefix(range, timestamp);
    vec![
        (format!("{prefix}.csv"), stats_csv(snapshot, range)),
        (
            format!("{prefix}.json"),
            serde_json::to_string_pretty(&stats_json(snapshot, range))
                .unwrap_or_else(|_| "{}".to_string()),
        ),
    ]
}

fn default_export_dir() -> std::path::PathBuf {
    default_export_dir_from(
        dirs::download_dir(),
        dirs::data_local_dir(),
        dirs::cache_dir(),
        std::env::temp_dir(),
    )
}

fn default_export_dir_from(
    download: Option<std::path::PathBuf>,
    data_local: Option<std::path::PathBuf>,
    cache: Option<std::path::PathBuf>,
    temp: std::path::PathBuf,
) -> std::path::PathBuf {
    if let Some(dir) = download {
        return dir.join("oc-stats");
    }
    if let Some(dir) = data_local {
        return dir.join("oc-stats").join("exports");
    }
    if let Some(dir) = cache {
        return dir.join("oc-stats").join("exports");
    }
    temp.join("oc-stats").join("exports")
}

pub fn exit_art_lines() -> Vec<String> {
    type NumStr = [&'static str; 4];
    const O: NumStr = ["    ", "█▀▀█", "█  █", "▀▀▀▀"];
    const C: NumStr = ["    ", "█▀▀▀", "█   ", "▀▀▀▀"];
    const S: NumStr = ["    ", "▄▀▀▀", "▀▀▀█", "▀▀▀ "];
    const T: NumStr = [" ▄  ", "▀█▀▀", " █  ", "  ▀▀"];
    const A: NumStr = ["    ", "█▀▀█", "█  █", "▀▀▀ ▀"];

    (0..O.len())
        .map(|idx| {
            let (o, c, s, t, a) = (O[idx], C[idx], S[idx], T[idx], A[idx]);
            // Dim foreground for `oc` and default terminal foreground for `stats`
            // avoids painted background blocks on custom terminal themes.
            format!(
                "  {oc}  {stats}",
                oc = format!("{o} {c}").dim(),
                stats = format!("{s} {t} {a} {t} {s}"),
            )
        })
        .collect()
}

pub fn print_exit_art() {
    for line in exit_art_lines() {
        eprintln!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::models_cache::PricingAvailability;
    use crate::db::models::{ImportStats, TokenUsage, UsageEvent};
    use std::collections::BTreeMap;

    fn test_pricing() -> PricingCatalog {
        PricingCatalog {
            models: BTreeMap::new(),
            cache_path: std::path::PathBuf::from("/tmp/models.json"),
            refresh_needed: false,
            availability: PricingAvailability::Empty,
            load_notice: None,
        }
    }

    fn test_event() -> UsageEvent {
        let now = Local::now();
        UsageEvent {
            session_id: "ses_1".to_string(),
            parent_session_id: None,
            session_title: None,
            session_started_at: Some(now),
            session_archived_at: None,
            project_name: None,
            project_path: None,
            provider_id: Some("openai".to_string()),
            model_id: "gpt-5".to_string(),
            agent: None,
            finish_reason: Some("stop".to_string()),
            tokens: TokenUsage {
                input: 10,
                output: 20,
                cache_read: 0,
                cache_write: 0,
            },
            created_at: Some(now),
            completed_at: Some(now),
            stored_cost_usd: None,
        }
    }

    fn test_data(events: Vec<UsageEvent>) -> AppData {
        AppData {
            events,
            messages: Vec::new(),
            session_records: Vec::new(),
            import_stats: ImportStats::default(),
        }
    }

    fn test_app(data: AppData, input_options: InputOptions) -> App {
        App::new(
            data,
            test_pricing(),
            Theme::builtin_dark(),
            ZeroCostBehavior::KeepZero,
            input_options,
            Page::Overview,
            TimeRange::All,
            View::default(),
            Brand::default(),
            None,
        )
    }

    fn no_input_options() -> InputOptions {
        InputOptions {
            database_path: None,
            hermes_path: None,
            pi_sessions_dir: None,
        }
    }

    fn app_with(page: Page, range: TimeRange, events: Vec<UsageEvent>) -> App {
        App::new(
            test_data(events),
            test_pricing(),
            Theme::builtin_dark(),
            ZeroCostBehavior::KeepZero,
            no_input_options(),
            page,
            range,
            View::default(),
            Brand::default(),
            None,
        )
    }

    fn frame_text(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_share_card_capture_uses_the_fixed_content_width() {
        let app = test_app(test_data(Vec::new()), no_input_options());
        let buffer = app.capture_current_page_buffer().unwrap();

        assert_eq!(buffer.area.width, CONTENT_WIDTH);
        assert_eq!(buffer.area.height, VIEWPORT_HEIGHT);
    }

    #[test]
    fn a_wide_terminal_leaves_the_extra_columns_blank() {
        let app = app_with(Page::Overview, TimeRange::All, vec![test_event()]);
        let width = MAX_CONTENT_WIDTH + 60;
        let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let buffer = terminal.backend().buffer().clone();

        for y in 0..buffer.area.height {
            for x in MAX_CONTENT_WIDTH..buffer.area.width {
                let symbol = buffer
                    .cell((x, y))
                    .map(|cell| cell.symbol())
                    .unwrap_or(" ");
                assert_eq!(symbol, " ", "cell ({x}, {y}) is drawn past the canvas");
            }
        }
    }

    fn an_event_dated(days_ago: i64) -> UsageEvent {
        let when = Local::now() - chrono::Duration::days(days_ago);
        let mut event = test_event();
        event.created_at = Some(when);
        event.session_started_at = Some(when);
        event
    }

    #[test]
    fn the_overview_offers_no_range_selector_and_the_list_pages_do() {
        let header_line = |app: &App| {
            let frame = frame_text(app, 100, 24);
            frame
                .lines()
                .find(|line| line.contains("Overview"))
                .unwrap_or_default()
                .to_string()
        };

        let overview = app_with(Page::Overview, TimeRange::Last7Days, vec![test_event()]);
        let header = header_line(&overview);

        assert!(header.contains("Overview"), "{header}");
        for range in ["Today", "7d", "30d"] {
            assert!(
                !header.contains(range),
                "the overview has no range selector, found {range}: {header}"
            );
        }

        for page in [Page::Models, Page::Providers] {
            let app = app_with(page, TimeRange::Last7Days, vec![test_event()]);
            let header = header_line(&app);
            assert!(
                header.contains("7d") && header.contains("30d"),
                "{page:?} keeps its range selector, nothing clipped: {header}"
            );
            assert!(
                !header.contains("Today"),
                "{page:?} does not offer Today: {header}"
            );
        }

        let sessions = app_with(Page::Sessions, TimeRange::Last7Days, vec![test_event()]);
        let header = header_line(&sessions);
        for range in ["Today", "7d", "30d"] {
            assert!(header.contains(range), "Sessions offers {range}: {header}");
        }
    }

    #[test]
    fn the_overview_is_all_time_whatever_the_selected_range_is() {
        // Two events, one well outside the 7-day window.
        let events = vec![an_event_dated(40), an_event_dated(0)];

        let mut app = app_with(Page::Models, TimeRange::Last7Days, events);
        assert_eq!(
            app.snapshot.overview.total_tokens, 30,
            "the list pages obey the selected range"
        );

        app.set_page(Page::Overview);
        assert_eq!(app.range, TimeRange::Last7Days, "the choice is remembered");
        assert_eq!(
            app.effective_range(),
            TimeRange::All,
            "the overview is always all time"
        );
        assert_eq!(
            app.snapshot.overview.total_tokens, 60,
            "the overview shows the old event too"
        );

        app.set_page(Page::Models);
        assert_eq!(
            app.snapshot.overview.total_tokens, 30,
            "returning to a list page applies the remembered range again"
        );
    }

    #[test]
    fn the_range_keys_do_nothing_on_the_overview_and_work_on_the_list_pages() {
        let key = |code: KeyCode| KeyEvent::new(code, KeyModifiers::NONE);

        let mut app = app_with(Page::Overview, TimeRange::Last7Days, vec![test_event()]);
        app.handle_key(key(KeyCode::Char('t')));
        assert_eq!(
            app.range,
            TimeRange::Last7Days,
            "'t' is not a range toggle here"
        );
        app.handle_key(key(KeyCode::Char('3')));
        assert_eq!(
            app.range,
            TimeRange::Last7Days,
            "'3' is not a range shortcut here"
        );

        app.set_page(Page::Providers);
        app.handle_key(key(KeyCode::Char('t')));
        assert_eq!(
            app.range,
            TimeRange::Last30Days,
            "'t' skips Today on Providers"
        );
        app.handle_key(key(KeyCode::Char('2')));
        assert_eq!(
            app.range,
            TimeRange::Last7Days,
            "'2' picks the second range of the strip"
        );
        app.handle_key(key(KeyCode::Char('3')));
        assert_eq!(
            app.range,
            TimeRange::Last30Days,
            "'3' picks the third range of the strip"
        );

        app.set_page(Page::Sessions);
        app.handle_key(key(KeyCode::Char('2')));
        assert_eq!(app.range, TimeRange::Today, "Sessions still offers Today");
        app.handle_key(key(KeyCode::Char('t')));
        assert_eq!(
            app.range,
            TimeRange::Last7Days,
            "Sessions cycles on from Today"
        );
    }

    #[test]
    fn today_on_sessions_becomes_7d_on_models_and_providers() {
        let mut app = app_with(Page::Sessions, TimeRange::Today, vec![test_event()]);
        assert_eq!(app.range, TimeRange::Today);

        for page in [Page::Models, Page::Providers] {
            app.set_page(Page::Sessions);
            app.range = TimeRange::Today;
            app.recompute();
            app.set_page(page);
            assert_eq!(
                app.range,
                TimeRange::Last7Days,
                "{page:?} must not keep Today"
            );
            assert_eq!(app.effective_range(), TimeRange::Last7Days);
        }

        app.set_page(Page::Sessions);
        assert_eq!(
            app.range,
            TimeRange::Last7Days,
            "the coerced range is remembered"
        );
    }

    #[test]
    fn a_configured_today_opens_as_7d_on_models_and_providers() {
        for page in [Page::Models, Page::Providers] {
            let app = app_with(page, TimeRange::Today, vec![test_event()]);
            assert_eq!(app.range, TimeRange::Last7Days, "{page:?}");
            assert_eq!(app.effective_range(), TimeRange::Last7Days);
        }

        let sessions = app_with(Page::Sessions, TimeRange::Today, vec![test_event()]);
        assert_eq!(sessions.range, TimeRange::Today);
        assert_eq!(sessions.effective_range(), TimeRange::Today);

        let overview = app_with(Page::Overview, TimeRange::Today, vec![test_event()]);
        assert_eq!(
            overview.range,
            TimeRange::Today,
            "the overview keeps Today for Sessions"
        );
        assert_eq!(overview.effective_range(), TimeRange::All);
    }

    #[test]
    fn the_range_strip_never_clips_in_a_narrow_terminal() {
        // 70 columns is the content width; below that the full strip cannot fit, so the
        // active range is shown alone rather than a cut-off label.
        let app = app_with(Page::Models, TimeRange::Last30Days, vec![test_event()]);

        let wide = frame_text(&app, 100, 24);
        let wide_header = wide
            .lines()
            .find(|line| line.contains("Overview"))
            .unwrap_or_default()
            .to_string();
        assert!(
            wide_header.contains("All") && wide_header.contains("30d"),
            "the full strip fits the content width: {wide_header}"
        );
        assert!(
            !wide_header.contains("Today"),
            "Models never offers Today: {wide_header}"
        );

        let narrow = frame_text(&app, 50, 24);
        let narrow_header = narrow
            .lines()
            .find(|line| line.contains("Overview"))
            .unwrap_or_default()
            .to_string();
        assert!(
            narrow_header.contains("30d"),
            "the selected range is still readable when narrow: {narrow_header}"
        );
        assert!(
            !narrow_header.contains("Today"),
            "the other ranges step aside rather than clip: {narrow_header}"
        );
    }

    #[test]
    fn the_sessions_tab_and_active_range_never_merge_into_one_pill() {
        for width in [CONTENT_WIDTH, 100, 50] {
            let app = app_with(Page::Sessions, TimeRange::All, vec![test_event()]);
            let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
            terminal.draw(|frame| app.render(frame)).unwrap();
            let buffer = terminal.backend().buffer();

            let header_y = (0..buffer.area.height)
                .find(|&y| {
                    let row: String = (0..buffer.area.width)
                        .map(|x| buffer.cell((x, y)).map(|c| c.symbol()).unwrap_or(" "))
                        .collect();
                    row.contains("Sessions")
                })
                .expect("header row is drawn");
            let row: String = (0..buffer.area.width)
                .map(|x| {
                    buffer
                        .cell((x, header_y))
                        .map(|c| c.symbol())
                        .unwrap_or(" ")
                })
                .collect();

            let cells: Vec<&str> = (0..buffer.area.width)
                .map(|x| buffer.cell((x, header_y)).map(|c| c.symbol()).unwrap_or(" "))
                .collect();
            let find_cell_seq = |needle: &str| -> usize {
                let target: Vec<String> = needle.chars().map(|c| c.to_string()).collect();
                (0..=cells.len().saturating_sub(target.len()))
                    .find(|&i| {
                        target
                            .iter()
                            .enumerate()
                            .all(|(j, ch)| cells[i + j] == ch.as_str())
                    })
                    .unwrap_or_else(|| panic!("missing {needle:?} in {row:?}"))
            };

            let sessions_end = find_cell_seq("Sessions") + "Sessions".chars().count() + 1;
            let all_start = find_cell_seq("All") - 1;
            assert!(
                all_start > sessions_end,
                "expected a gap between Sessions and All at width {width}: {row:?}"
            );
            let gap_cells: Vec<_> = (sessions_end..all_start)
                .filter_map(|x| buffer.cell((x as u16, header_y)))
                .collect();
            assert!(
                gap_cells.iter().all(|c| c.bg != app.theme.tab_active_bg),
                "gap cells must not carry active pill background at width {width}: {row:?}"
            );
            assert!(
                gap_cells.iter().any(|c| c.symbol() == "│"),
                "expected '│' separator between tabs and ranges at width {width}: {row:?}"
            );
        }
    }

    #[test]
    fn the_footer_hints_are_spaced_and_never_clipped() {
        let app = app_with(Page::Overview, TimeRange::All, vec![test_event()]);

        let footer = |width: u16| {
            frame_text(&app, width, 24)
                .lines()
                .last()
                .unwrap_or_default()
                .to_string()
        };

        // Wide: every hint, separated rather than run together.
        let wide = footer(100);
        for hint in [
            "tab pages",
            "t range",
            "f find",
            "s/^s share",
            "e export",
            "r/R reload",
            "q quit",
        ] {
            assert!(wide.contains(hint), "missing {hint:?} in {wide:?}");
        }
        assert!(wide.contains(" · "), "hints are separated: {wide:?}");

        // Narrow: hints drop off the end instead of being cut in half.
        let narrow = footer(40);
        assert!(narrow.contains("tab pages"), "{narrow:?}");
        assert!(!narrow.contains("qui"), "no half-drawn hint: {narrow:?}");
        for hint in FOOTER_HINTS {
            let drawn = narrow.contains(&format!("{} {}", hint.0, hint.1));
            let action_only = narrow.contains(hint.1);
            assert!(
                drawn || !action_only,
                "{} appears without its key: {narrow:?}",
                hint.1
            );
        }
    }

    #[test]
    fn long_footer_status_truncates_with_ellipsis_inside_area_width() {
        let mut app = app_with(Page::Overview, TimeRange::All, vec![test_event()]);
        app.set_status(
            "Exported oc-stats-all-1700000000.csv, oc-stats-all-1700000000.json",
        );

        let frame = frame_text(&app, 60, 23);
        let footer = frame.lines().last().unwrap_or_default().trim();

        assert!(footer.starts_with("Exported "), "footer was: {footer:?}");
        assert!(
            footer.ends_with("..."),
            "expected ellipsis truncation in footer: {footer:?}"
        );
        assert!(
            UnicodeWidthStr::width(footer) <= 58,
            "footer exceeded padded width: {footer:?}"
        );
    }

    #[test]
    fn short_terminal_preserves_header_divider_and_footer() {
        let app = app_with(Page::Overview, TimeRange::All, vec![test_event()]);
        let frame = frame_text(&app, 100, 14);
        let lines: Vec<&str> = frame.lines().collect();

        assert_eq!(lines.len(), 14);
        assert!(
            lines[0].contains("Loaded"),
            "divider missing on short terminal:\n{frame}"
        );
        assert!(
            lines[1].contains("Overview") && lines[1].contains("Sessions"),
            "header missing on short terminal:\n{frame}"
        );
        assert!(
            lines.last().unwrap_or(&"").contains("tab pages"),
            "footer missing on short terminal:\n{frame}"
        );
        assert!(
            frame.contains("Total tokens:"),
            "overview metrics missing on short terminal:\n{frame}"
        );
    }

    #[test]
    fn an_active_filter_is_stated_on_the_rule() {
        let data = test_data(vec![test_event()]);
        let filtered = App::new(
            data.clone(),
            test_pricing(),
            Theme::builtin_dark(),
            ZeroCostBehavior::KeepZero,
            no_input_options(),
            Page::Overview,
            TimeRange::All,
            View {
                project: Some("demo".to_string()),
                pinned_models: Vec::new(),
                pinned_providers: Vec::new(),
            },
            Brand::default(),
            None,
        );

        let rule = frame_text(&filtered, 100, 24)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();
        assert!(rule.contains("project: demo"), "{rule:?}");
        assert!(rule.contains("Loaded "), "{rule:?}");

        let plain = test_app(data, no_input_options());
        let rule = frame_text(&plain, 100, 24)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();
        assert!(!rule.contains("project:"), "no filter, no notice: {rule:?}");
    }

    #[test]
    fn the_favourite_model_leads_the_facts() {
        // The favourite opens the block of facts about the numbers.
        let now = Local::now();
        let mut event = test_event();
        event.created_at = Some(now);
        event.session_started_at = Some(now);
        event.stored_cost_usd = Some(rust_decimal::Decimal::ONE);

        let app = App::new(
            test_data(vec![event]),
            test_pricing(),
            Theme::builtin_dark(),
            ZeroCostBehavior::KeepZero,
            no_input_options(),
            Page::Overview,
            TimeRange::All,
            View::default(),
            Brand::default(),
            None,
        );
        let lines: Vec<String> = frame_text(&app, 100, 24)
            .lines()
            .map(str::to_string)
            .collect();
        let row = |needle: &str| {
            lines
                .iter()
                .position(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("{needle:?} is not on screen: {lines:?}"))
        };

        let favourite = row("Favorite model");
        let total_tokens = row("Total tokens");

        assert!(favourite < total_tokens, "the favourite opens the block");
    }

    fn branded_app(tagline: Option<&str>, comparison: bool) -> App {
        App::new(
            test_data(vec![test_event()]),
            test_pricing(),
            Theme::builtin_dark(),
            ZeroCostBehavior::KeepZero,
            no_input_options(),
            Page::Overview,
            TimeRange::All,
            View::default(),
            Brand {
                tagline: tagline.map(str::to_string),
                show_comparison: comparison,
                show_exit_art: true,
            },
            None,
        )
    }

    #[test]
    fn a_configured_tagline_replaces_the_header_label() {
        let frame = frame_text(&branded_app(Some("Ship it"), true), 100, 24);

        assert!(frame.contains("Ship it"), "{frame}");
        assert!(
            !frame.contains("Favorite model:"),
            "the generic label is replaced, not repeated: {frame}"
        );
    }

    #[test]
    fn unset_brand_values_render_exactly_as_today() {
        let frame = frame_text(&branded_app(None, true), 100, 24);

        assert!(frame.contains("Favorite model:"), "{frame}");
    }

    #[test]
    fn turning_the_comparison_off_hides_its_sentence() {
        let shown = frame_text(&branded_app(None, true), 100, 24);
        let hidden = frame_text(&branded_app(None, false), 100, 24);

        assert!(
            shown.contains("About ") || shown.contains("No activity yet"),
            "{shown}"
        );
        assert!(
            !hidden.contains("About ") && !hidden.contains("No activity yet"),
            "no sentence when off: {hidden}"
        );
    }

    #[test]
    fn the_share_summary_uses_the_configured_tagline() {
        let branded = branded_app(Some("Ship it"), true);
        let plain = branded_app(None, true);

        assert!(
            branded
                .current_page_summary()
                .starts_with("Ship it All time"),
            "{}",
            branded.current_page_summary()
        );
        assert!(
            plain
                .current_page_summary()
                .starts_with("oc-stats All time"),
            "{}",
            plain.current_page_summary()
        );
    }

    #[test]
    fn an_automatic_reload_preserves_everything_the_manual_one_does() {
        // Drives the reload path directly: no sleeping, no timer. The timer only decides
        // *when* reload runs; what it preserves is decided here.
        let mut app = test_app(test_data(vec![test_event()]), no_input_options());
        assert!(app.reload_every.is_none());

        app.page = Page::Models;
        app.range = TimeRange::Last7Days;
        app.focused_index = 0;
        app.reload_every = Some(std::time::Duration::from_secs(60));

        app.auto_reload();

        // The timer reads in the background, like `R`, rather than blocking the loop.
        assert!(app.reload_in_flight);
        // A tick while that read is running starts nothing and says nothing.
        app.auto_reload();
        assert!(!frame_text(&app, 100, 24).contains("already in progress"));

        // Without a runtime the read ran inline, so exactly one result is queued.
        let result = app.reload_updates.try_recv().expect("a reload is queued");
        assert!(
            app.reload_updates.try_recv().is_err(),
            "only one read started"
        );
        app.finish_background_reload(result);
        assert!(!app.reload_in_flight);

        assert_eq!(app.page, Page::Models);
        assert_eq!(app.range, TimeRange::Last7Days);
        assert_eq!(app.focused_index, 0);
        assert_eq!(app.reload_every, Some(std::time::Duration::from_secs(60)));
        let frame = frame_text(&app, 100, 24);
        assert!(
            frame.contains("Reloaded usage data from disk") || frame.contains("Reload failed"),
            "the reload reports itself: {frame}"
        );
    }

    #[test]
    fn an_unmatched_project_names_itself_in_the_empty_state() {
        let app = App::new(
            test_data(vec![test_event()]),
            test_pricing(),
            Theme::builtin_dark(),
            ZeroCostBehavior::KeepZero,
            no_input_options(),
            Page::Models,
            TimeRange::All,
            View {
                project: Some("absent".to_string()),
                pinned_models: Vec::new(),
                pinned_providers: Vec::new(),
            },
            Brand::default(),
            None,
        );

        let frame = frame_text(&app, 100, 24);
        assert!(
            frame.contains("No model activity in this time range (absent)."),
            "{frame}"
        );
        assert!(frame.contains("project: absent"), "{frame}");
    }

    #[test]
    fn a_wide_project_name_does_not_push_the_read_time_off_the_rule() {
        let app = App::new(
            test_data(Vec::new()),
            test_pricing(),
            Theme::builtin_dark(),
            ZeroCostBehavior::KeepZero,
            no_input_options(),
            Page::Overview,
            TimeRange::All,
            View {
                project: Some("项目".to_string()),
                pinned_models: Vec::new(),
                pinned_providers: Vec::new(),
            },
            Brand::default(),
            None,
        );
        let time = app.last_read.format("%H:%M:%S").to_string();
        let rule = frame_text(&app, 32, 24)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();

        assert!(
            rule.contains(&time),
            "the read time must stay whole beside a wide project name: {rule:?}"
        );
    }

    #[test]
    fn the_read_time_rides_the_rule_and_leaves_the_footer_to_the_hints() {
        let app = app_with(Page::Models, TimeRange::All, vec![test_event()]);
        let frame = frame_text(&app, 100, 24);
        let mut lines = frame.lines();

        let rule = lines.next().unwrap_or_default().to_string();
        let footer = lines.last().unwrap_or_default().to_string();

        assert!(
            rule.contains("Loaded "),
            "the rule carries the time: {rule:?}"
        );
        assert!(
            rule.matches('─').count() < rule.chars().count(),
            "the rule is shortened to make room rather than overlapping: {rule:?}"
        );
        assert!(
            !footer.contains("Loaded"),
            "the footer is left to the hints: {footer:?}"
        );
    }

    #[test]
    fn the_share_and_export_of_the_overview_are_all_time() {
        let app = app_with(Page::Overview, TimeRange::Last7Days, vec![test_event()]);

        assert_eq!(app.effective_range(), TimeRange::All);
        assert!(
            share_card_file_name(app.effective_range(), 1_700_000_000).starts_with("oc-stats-all-"),
            "the overview's artifacts are named for all time"
        );
        assert!(
            app.current_page_summary().starts_with("oc-stats All time"),
            "and the shared summary says all time: {}",
            app.current_page_summary()
        );
    }

    #[test]
    fn the_configured_page_is_the_one_the_first_frame_draws() {
        // State says which page is open; the drawn frame proves that is the page on
        // screen, which is what "the app opens on it" means.
        let app = App::new(
            test_data(vec![test_event()]),
            test_pricing(),
            Theme::builtin_dark(),
            ZeroCostBehavior::KeepZero,
            no_input_options(),
            Page::Sessions,
            TimeRange::Last7Days,
            View::default(),
            Brand::default(),
            None,
        );

        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let drawn = terminal.backend().buffer().clone();

        let text: String = drawn.content().iter().map(|cell| cell.symbol()).collect();
        assert!(
            text.contains("Sessions"),
            "the tab bar must show the configured page: {text}"
        );
        // The session from the event is listed, which only the Sessions page renders.
        assert!(
            text.contains("Session ses_1"),
            "the Sessions page must be the one drawn: {text}"
        );
        assert!(
            text.contains("Active days"),
            "the session detail pane must be the one drawn: {text}"
        );
        assert!(
            text.contains("7d"),
            "the configured range must be the one highlighted: {text}"
        );
    }

    #[test]
    fn opens_on_the_configured_page_and_range() {
        // What `[app] page` and `[app] range` resolve to is what the app opens with, and
        // the first snapshot is built for that range rather than for all time.
        let old = Local::now() - chrono::Duration::days(40);
        let mut event = test_event();
        event.created_at = Some(old);
        event.session_started_at = Some(old);

        let app = App::new(
            test_data(vec![event]),
            test_pricing(),
            Theme::builtin_dark(),
            ZeroCostBehavior::KeepZero,
            no_input_options(),
            Page::Sessions,
            TimeRange::Last7Days,
            View::default(),
            Brand::default(),
            None,
        );

        assert_eq!(app.page, Page::Sessions);
        assert_eq!(app.range, TimeRange::Last7Days);
        assert!(
            app.snapshot.models.is_empty(),
            "the first snapshot must be built for the configured range, not for all time"
        );
    }

    #[test]
    fn reload_replaces_snapshot_and_preserves_view_state() {
        let mut app = test_app(test_data(Vec::new()), no_input_options());
        assert!(app.snapshot.models.is_empty());
        app.page = Page::Models;
        app.range = TimeRange::Last7Days;
        app.search = Some(SearchState::new(vec!["gpt-5".to_string()], 0));
        let previous_read = app.last_read;

        app.finish_reload(test_data(vec![test_event()]));

        assert_eq!(app.snapshot.models.len(), 1);
        assert_eq!(app.data.events.len(), 1);
        assert_eq!(app.page, Page::Models);
        assert_eq!(app.range, TimeRange::Last7Days);
        assert_eq!(app.focused_index, 0);
        assert!(app.search.is_some());
        assert!(app.last_read >= previous_read);
        let frame = frame_text(&app, 100, 24);
        assert!(
            frame.lines().next().unwrap_or_default().contains("Loaded"),
            "the rule carries the read time: {frame}"
        );
        assert!(
            frame.contains("Reloaded usage data from disk"),
            "the reload notice takes the footer: {frame}"
        );

        // Once the notice expires, the hints are back in the footer.
        app.status_message = None;
        let frame = frame_text(&app, 100, 24);
        assert!(
            frame.contains("tab") && frame.contains("pages"),
            "the hints return: {frame}"
        );
    }

    #[test]
    fn a_reload_clamps_a_focus_past_the_new_rows() {
        let mut richer = test_event();
        richer.model_id = "claude-4".to_string();
        let mut app = app_with(
            Page::Models,
            TimeRange::All,
            vec![test_event(), richer],
        );
        app.focused_index = 1;

        app.finish_reload(test_data(vec![test_event()]));

        assert_eq!(app.focused_index, 0);
        let frame = frame_text(&app, 100, 24);
        assert!(frame.contains("gpt-5"), "{frame}");
        assert!(
            !frame.contains("No model activity"),
            "the remaining row must still have its detail: {frame}"
        );
    }

    #[test]
    fn a_reload_rebuilds_an_open_search_over_the_new_rows() {
        let mut app = app_with(Page::Models, TimeRange::All, vec![test_event()]);
        app.enter_search();
        app.search.as_mut().unwrap().query = "gpt".to_string();
        app.update_search_filter();

        // The old result indices point at rows that are about to disappear.
        app.finish_reload(test_data(Vec::new()));

        let search = app.search.as_ref().expect("the find panel stays open");
        assert_eq!(search.query, "gpt", "the typed query is kept");
        assert!(search.filtered_indices.is_empty());
        // Rendering the stale indices would panic before the rebuild.
        let frame = frame_text(&app, 100, 24);
        assert!(frame.contains("0/0"), "{frame}");
    }

    #[test]
    fn reload_failure_keeps_old_snapshot() {
        use crate::db::errors::Error;

        let mut app = test_app(test_data(vec![test_event()]), no_input_options());
        assert_eq!(app.snapshot.models.len(), 1);

        // A failure must not depend on which files exist on the test machine: any bad
        // database path falls through to the real database when one is present, so the
        // error is constructed directly instead.
        app.apply_reload(Err(Error::database_not_found(vec![])));

        assert_eq!(app.snapshot.models.len(), 1);
        assert_eq!(app.data.events.len(), 1);
        let frame = frame_text(&app, 100, 24);
        assert!(frame.contains("Reload failed"), "footer was: {frame}");
        assert!(
            frame.lines().next().unwrap_or_default().contains("Loaded"),
            "the read time stays on the rule: {frame}"
        );
    }

    fn loading_app() -> App {
        App::loading(
            test_pricing(),
            Theme::builtin_dark(),
            ZeroCostBehavior::KeepZero,
            no_input_options(),
            Page::Models,
            TimeRange::Last7Days,
            View::default(),
            Brand::default(),
            None,
        )
    }

    #[test]
    fn loading_shell_renders_before_data_arrives() {
        // No `begin_initial_load`: constructing the shell must do no IO at all.
        let app = loading_app();

        assert!(app.snapshot.models.is_empty());
        let frame = frame_text(&app, 100, 24);
        assert!(frame.contains("Loading usage data"), "{frame}");
        assert!(!frame.contains("gpt-5"), "no data rows yet: {frame}");
    }

    #[test]
    fn failed_initial_load_shows_error_with_retry() {
        use crate::db::errors::Error;

        let mut app = loading_app();
        app.apply_reload(Err(Error::database_not_found(vec![])));

        let frame = frame_text(&app, 100, 24);
        assert!(frame.contains("Failed to load usage data"), "{frame}");
        assert!(frame.contains("retry"), "{frame}");
        assert!(app.snapshot.models.is_empty());
    }

    #[test]
    fn failed_initial_load_wraps_long_detail_without_clipping() {
        use crate::db::errors::Error;
        use std::path::PathBuf;

        let mut app = loading_app();
        app.apply_reload(Err(Error::database_not_found(vec![
            PathBuf::from("/first/candidate/opencode/opencode.db"),
            PathBuf::from("/second/candidate/local/opencode/opencode.db"),
            PathBuf::from("/third/candidate/trailing-sentinel/opencode.db"),
        ])));

        let frame = frame_text(&app, 60, 18);
        assert!(frame.contains("Failed to load usage data"), "{frame}");
        assert!(frame.contains("/first/candidate/"), "{frame}");
        assert!(
            frame.contains("trailing-sentinel/opencode.db"),
            "wrapped notice must preserve trailing detail:\n{frame}"
        );
        assert!(frame.contains("R retry"), "{frame}");
    }

    #[test]
    fn initial_load_transitions_to_ready() {
        let mut app = loading_app();
        app.finish_reload(test_data(vec![test_event()]));

        let frame = frame_text(&app, 100, 24);
        assert!(frame.contains("gpt-5"), "the list page draws data: {frame}");
        assert!(!frame.contains("Loading usage data"), "{frame}");
    }

    #[test]
    fn keys_are_gated_until_the_first_load_lands() {
        let mut app = loading_app();
        let range_before = app.range;

        // Range, find, share and export keys do nothing while loading.
        for key in [
            KeyCode::Char('3'),
            KeyCode::Char('f'),
            KeyCode::Char('s'),
            KeyCode::Char('e'),
            KeyCode::Tab,
        ] {
            app.handle_key(KeyEvent::new(key, KeyModifiers::empty()));
        }
        assert!(!app.should_quit);
        assert!(app.search.is_none());
        assert_eq!(app.range, range_before);

        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::empty()));
        assert!(app.should_quit);
    }

    #[test]
    fn retry_after_failure_starts_a_read() {
        use crate::db::errors::Error;

        let mut app = loading_app();
        app.apply_reload(Err(Error::database_not_found(vec![])));
        app.begin_initial_load();

        // Without a runtime the read runs inline, exactly like `R`: either way a
        // result is queued and the footer says a read is (or was) running.
        assert!(app.reload_updates.try_recv().is_ok());
    }

    #[test]
    fn revisiting_a_range_serves_the_cached_snapshot() {
        let mut app = app_with(Page::Models, TimeRange::Last7Days, vec![test_event()]);
        let cold_7d = stats_json(
            &crate::analytics::build_snapshot_view(
                &app.data,
                &app.pricing,
                TimeRange::Last7Days,
                ZeroCostBehavior::KeepZero,
                View::default(),
            ),
            TimeRange::Last7Days,
        );
        assert_eq!(stats_json(&app.snapshot, TimeRange::Last7Days), cold_7d);

        // Visit another range and come back: the same JSON, no rebuild.
        app.range = TimeRange::All;
        app.recompute();
        app.range = TimeRange::Last7Days;
        app.recompute();

        assert_eq!(stats_json(&app.snapshot, TimeRange::Last7Days), cold_7d);
        assert_eq!(app.snapshot_cache.len(), 2);
    }

    #[test]
    fn cached_snapshots_agree_with_cold_builds_on_every_range() {
        let app = app_with(Page::Models, TimeRange::All, vec![test_event()]);
        for range in TimeRange::ALL {
            // Today lives on Sessions; the other three are shared with Models.
            let page = if range == TimeRange::Today {
                Page::Sessions
            } else {
                Page::Models
            };
            let cold = crate::analytics::build_snapshot_view(
                &app.data,
                &app.pricing,
                range,
                ZeroCostBehavior::KeepZero,
                View::default(),
            );
            let app = app_with(page, range, vec![test_event()]);
            // One entry per visited range, each identical to a cold build.
            assert_eq!(stats_json(&app.snapshot, range), stats_json(&cold, range));
            assert!(app.snapshot_cache_len() == 1);
        }
    }

    #[test]
    fn reload_clears_the_snapshot_cache() {
        let mut app = app_with(Page::Models, TimeRange::Last7Days, vec![test_event()]);
        app.range = TimeRange::All;
        app.recompute();
        assert_eq!(app.snapshot_cache.len(), 2);

        let mut richer = test_event();
        richer.model_id = "claude-4".to_string();
        app.finish_reload(test_data(vec![test_event(), richer]));

        // One entry: the current range rebuilt from the new data.
        assert_eq!(app.snapshot_cache.len(), 1);
        let ids: Vec<&str> = app
            .snapshot
            .models
            .iter()
            .map(|row| row.id.as_str())
            .collect();
        assert!(ids.contains(&"claude-4"), "{ids:?}");
    }

    #[test]
    fn different_days_cache_separately() {
        let mut app = app_with(Page::Models, TimeRange::Last7Days, vec![test_event()]);
        let today = current_local_date();
        let yesterday = today - chrono::Duration::days(1);
        let _ = app.cached_snapshot(TimeRange::Last7Days, today);
        let _ = app.cached_snapshot(TimeRange::Last7Days, yesterday);
        // The day is part of the key, so a midnight rollover rebuilds once.
        assert_eq!(app.snapshot_cache.len(), 2);
    }

    #[test]
    fn reload_key_is_wired_regardless_of_database() {
        let mut app = test_app(test_data(vec![test_event()]), no_input_options());

        app.handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::empty()));

        // The key starts a background reload instead of blocking: the flag is set and
        // the footer says so, while the rule keeps its timestamp throughout.
        assert!(app.reload_in_flight);
        let frame = frame_text(&app, 100, 24);
        assert!(frame.contains("Reloading usage data from disk"), "{frame}");
        assert!(
            frame.lines().next().unwrap_or_default().contains("Loaded"),
            "{frame}"
        );

        // A second press while one is running starts nothing new.
        app.handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::empty()));
        let frame = frame_text(&app, 100, 24);
        assert!(frame.contains("already in progress"), "{frame}");

        // Without a runtime the read runs inline, so the queued result is already
        // there: completing the cycle clears the flag and reports what happened.
        // With a database present this reloads real data, without one it reports the
        // failure; either way the key reaches reload and the rule keeps its timestamp.
        let result = app.reload_updates.try_recv().expect("a reload is queued");
        app.finish_background_reload(result);
        assert!(!app.reload_in_flight);
        let frame = frame_text(&app, 100, 24);
        assert!(
            frame.contains("Reloaded usage data from disk") || frame.contains("Reload failed"),
            "{frame}"
        );
        assert!(
            frame.lines().next().unwrap_or_default().contains("Loaded"),
            "{frame}"
        );

        // The range moved to 't', so lowercase 'r' is the same reload key.
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::empty()));
        assert!(app.reload_in_flight, "lowercase r also reloads");
        let result = app.reload_updates.try_recv().expect("a reload is queued");
        app.finish_background_reload(result);
        assert!(!app.reload_in_flight);
    }

    #[test]
    fn c_key_toggles_chart_scope_without_breaking_ctrl_c() {
        let mut app = app_with(Page::Overview, TimeRange::All, vec![test_event()]);
        assert_eq!(app.chart_scope, ChartScope::Focused);

        // Ignored on Overview and Sessions.
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert_eq!(app.chart_scope, ChartScope::Focused);
        app.set_page(Page::Sessions);
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert_eq!(app.chart_scope, ChartScope::Focused);

        // Toggles on Models and Providers.
        app.set_page(Page::Models);
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert_eq!(app.chart_scope, ChartScope::Compare);
        app.set_page(Page::Providers);
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert_eq!(app.chart_scope, ChartScope::Focused);

        // Ctrl+C still quits even on Models/Providers.
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.should_quit);
    }

    #[test]
    fn search_accepts_non_ascii_unicode_characters() {
        let mut cjk = test_event();
        cjk.session_id = "ses_cjk".to_string();
        cjk.session_title = Some("修复登录页面的布局问题".to_string());
        let mut ascii = test_event();
        ascii.session_id = "ses_ascii".to_string();
        ascii.session_title = Some("Café layout".to_string());

        let mut app = app_with(Page::Sessions, TimeRange::All, vec![cjk, ascii]);
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
        for ch in ['修', '复'] {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }

        let search = app.search.as_ref().expect("search stays open");
        assert_eq!(search.query, "修复");
        assert_eq!(search.filtered_indices.len(), 1);

        // Accented characters and spaces also work.
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        for ch in ['c', 'a', 'f', 'é', ' '] {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let search = app.search.as_ref().expect("search stays open");
        assert_eq!(search.query, "café ");
        assert_eq!(search.filtered_indices.len(), 1);
    }

    use crate::analytics::build_snapshot;
    use crate::test_support::unique_temp_dir;
    use std::path::PathBuf;

    fn empty_snapshot() -> crate::analytics::AnalyticsSnapshot {
        let data = AppData {
            events: Vec::new(),
            messages: Vec::new(),
            session_records: Vec::new(),
            import_stats: ImportStats::default(),
        };
        let pricing = PricingCatalog {
            models: BTreeMap::new(),
            cache_path: PathBuf::from("/tmp/models.json"),
            refresh_needed: false,
            availability: PricingAvailability::Empty,
            load_notice: None,
        };
        build_snapshot(&data, &pricing, TimeRange::All, ZeroCostBehavior::KeepZero)
    }

    #[test]
    fn export_uses_timestamped_names_for_both_formats() {
        let snapshot = empty_snapshot();
        let documents = export_documents(&snapshot, TimeRange::Last7Days, 1_700_000_000);

        assert_eq!(documents.len(), 2);
        assert_eq!(documents[0].0, "oc-stats-7d-1700000000.csv");
        assert_eq!(documents[1].0, "oc-stats-7d-1700000000.json");
    }

    #[test]
    fn the_share_card_sorts_beside_the_exports() {
        let range = TimeRange::Last7Days;
        let timestamp = 1_700_000_000;
        let shared = share_card_file_name(range, timestamp);
        let exported = export_documents(&empty_snapshot(), range, timestamp);

        assert_eq!(shared, "oc-stats-7d-1700000000.png");
        assert_eq!(
            shared.trim_end_matches(".png"),
            exported[0].0.trim_end_matches(".csv"),
            "one base name for everything a run writes"
        );
    }

    #[test]
    fn export_content_matches_the_stats_serializers() {
        let snapshot = empty_snapshot();
        let documents = export_documents(&snapshot, TimeRange::All, 1_700_000_000);

        assert_eq!(
            documents[0].1,
            crate::stats_output::stats_csv(&snapshot, TimeRange::All),
        );
        assert!(documents[1].1.contains("\"range\": \"all\""));

        let dir = unique_temp_dir("export-test");
        std::fs::create_dir_all(&dir).unwrap();
        for (filename, content) in &documents {
            std::fs::write(dir.join(filename), content).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(dir.join(&documents[0].0)).unwrap(),
            documents[0].1,
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(&documents[1].0)).unwrap(),
            documents[1].1,
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn default_export_dir_prefers_user_dirs_and_avoids_cwd() {
        use std::path::PathBuf;

        let temp = PathBuf::from("/tmp");
        assert_eq!(
            default_export_dir_from(
                Some(PathBuf::from("/dl")),
                Some(PathBuf::from("/local")),
                Some(PathBuf::from("/cache")),
                temp.clone(),
            ),
            PathBuf::from("/dl").join("oc-stats"),
        );
        assert_eq!(
            default_export_dir_from(
                None,
                Some(PathBuf::from("/local")),
                Some(PathBuf::from("/cache")),
                temp.clone(),
            ),
            PathBuf::from("/local").join("oc-stats").join("exports"),
        );
        assert_eq!(
            default_export_dir_from(None, None, Some(PathBuf::from("/cache")), temp.clone()),
            PathBuf::from("/cache").join("oc-stats").join("exports"),
        );
        assert_eq!(
            default_export_dir_from(None, None, None, temp.clone()),
            temp.join("oc-stats").join("exports"),
        );

        let resolved = default_export_dir();
        assert!(resolved.is_absolute(), "{resolved:?}");
        assert_ne!(resolved, std::env::current_dir().unwrap());
    }

    #[test]
    fn prepare_share_job_and_export_write_outside_cwd() {
        let app_for_share = app_with(Page::Overview, TimeRange::All, vec![test_event()]);
        let job = app_for_share.prepare_share_job().unwrap();
        assert_eq!(
            job.png_path.parent(),
            Some(default_export_dir().as_path()),
            "{:?}",
            job.png_path
        );
        assert!(
            job.png_path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("oc-stats-all-") && name.ends_with(".png"))
        );

        let mut app_for_export = app_with(Page::Models, TimeRange::Last7Days, vec![test_event()]);
        let temp_root = unique_temp_dir("app-export");
        let nested = temp_root.join("oc-stats").join("exports");
        app_for_export.export_current_view_to(&nested);

        let status = app_for_export
            .status_message
            .as_ref()
            .map(|status| status.text.as_str())
            .unwrap_or_default();
        assert!(status.starts_with("Exported "), "{status}");
        let entries: Vec<_> = std::fs::read_dir(&nested)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(entries.iter().any(|name| name.ends_with(".csv")));
        assert!(entries.iter().any(|name| name.ends_with(".json")));

        std::fs::remove_dir_all(&temp_root).unwrap();
    }

    #[test]
    fn repeat_keys_advance_navigation_and_search_editing() {
        let rows = (1..=4)
            .map(|idx| {
                let mut event = test_event();
                event.model_id = format!("gpt-{idx}");
                event
            })
            .collect();
        let mut app = app_with(Page::Models, TimeRange::All, rows);

        let repeat_down = KeyEvent::new_with_kind(
            KeyCode::Char('j'),
            KeyModifiers::empty(),
            KeyEventKind::Repeat,
        );
        assert!(app.handle_event(Event::Key(repeat_down)));
        assert_eq!(app.focused_index, 1);

        // Repeat works in search input and Backspace too.
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::empty()));
        assert!(app.handle_event(Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('g'),
            KeyModifiers::empty(),
            KeyEventKind::Repeat,
        ))));
        assert!(app.handle_event(Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('p'),
            KeyModifiers::empty(),
            KeyEventKind::Repeat,
        ))));
        assert_eq!(app.search.as_ref().unwrap().query, "gp");

        assert!(app.handle_event(Event::Key(KeyEvent::new_with_kind(
            KeyCode::Backspace,
            KeyModifiers::empty(),
            KeyEventKind::Repeat,
        ))));
        assert_eq!(app.search.as_ref().unwrap().query, "g");
    }

    #[test]
    fn esc_does_not_quit_outside_search_and_quit_waits_for_pending_share() {
        let mut loading = loading_app();
        loading.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()));
        assert!(!loading.should_quit);

        let mut app = app_with(Page::Overview, TimeRange::All, vec![test_event()]);
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()));
        assert!(!app.should_quit, "Esc outside search must not quit");

        // Esc still closes search when open.
        app.set_page(Page::Models);
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::empty()));
        assert!(app.search.is_some());
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()));
        assert!(app.search.is_none());
        assert!(!app.should_quit);

        // Pending share waits cleanly for background completion before returning.
        app.copy_in_progress = true;
        let sender = app.clipboard_sender.clone();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                let _ = sender.send("Copied share card".to_string());
            });
            app.wait_for_pending_share().await;
        });
        assert!(!app.copy_in_progress);
    }

    #[test]
    fn pricing_update_during_loading_preserves_loading_status() {
        let mut app = loading_app();
        app.set_status("Reloading usage data from disk ...");

        let refreshed = PricingCatalog {
            models: BTreeMap::from([(
                "openai/gpt-5".to_string(),
                crate::cache::models_cache::ModelPricing {
                    input: rust_decimal::Decimal::ONE,
                    output: rust_decimal::Decimal::new(2, 0),
                    cache_write: rust_decimal::Decimal::ONE,
                    cache_read: rust_decimal::Decimal::new(1, 1),
                },
            )]),
            cache_path: std::path::PathBuf::from("/tmp/models.json"),
            refresh_needed: false,
            availability: PricingAvailability::Cached,
            load_notice: None,
        };

        assert!(!app.handle_pricing_update(Ok(refreshed)));
        assert_eq!(
            app.status_message.as_ref().unwrap().text,
            "Reloading usage data from disk ..."
        );
        assert!(app.pricing.models.contains_key("openai/gpt-5"));
    }

    #[test]
    fn day_rollover_recomputes_when_ready_and_idle_tick_needs_no_redraw() {
        let mut app = app_with(Page::Models, TimeRange::Last7Days, vec![test_event()]);
        let mut day = current_local_date();
        let same_day = day;
        assert!(!app.handle_day_rollover(&mut day, same_day));

        let next_day = day.succ_opt().unwrap();
        assert!(app.handle_day_rollover(&mut day, next_day));
        assert_eq!(day, next_day);
        assert_eq!(app.snapshot_cache_len(), 2);
    }

    #[test]
    fn list_page_jumps_home_end_mouse_clicks_and_resize_work() {
        let rows = (1..=25)
            .map(|idx| {
                let mut event = test_event();
                event.model_id = format!("gpt-{idx:02}");
                event
            })
            .collect();
        let mut app = app_with(Page::Models, TimeRange::All, rows);
        let _ = frame_text(&app, 100, 23);

        app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::empty()));
        assert_eq!(app.focused_index, 10);
        app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::empty()));
        assert_eq!(app.focused_index, 0);
        app.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::empty()));
        assert_eq!(app.focused_index, 24);
        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::empty()));
        assert_eq!(app.focused_index, 0);
        app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::empty()));
        assert_eq!(app.focused_index, 24);
        app.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::empty()));
        assert_eq!(app.focused_index, 0);

        // Scroll wheel moves focus cleanly and stops at bounds.
        assert!(app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::empty(),
        })));
        assert_eq!(app.focused_index, 1);
        assert!(app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::empty(),
        })));
        assert_eq!(app.focused_index, 0);

        // Clicking header "Sessions" tab switches to Sessions.
        let sessions_col = 1 + " Overview ".len() + " Models ".len() + " Providers ".len() + 2;
        assert!(app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: sessions_col as u16,
            row: 1,
            modifiers: KeyModifiers::empty(),
        })));
        assert_eq!(app.page, Page::Sessions);

        // Resize marks dirty for immediate redraw.
        assert!(app.handle_event(Event::Resize(120, 40)));
    }

    #[test]
    fn exit_art_has_no_hardcoded_background_colors() {
        let lines = exit_art_lines();
        assert_eq!(lines.len(), 4);
        let joined = lines.join("\n");
        // 40/47/100/107 are ANSI background SGR codes (black/white/bright black/bright white).
        for forbidden in ["[40m", "[47m", "[100m", "[107m"] {
            assert!(
                !joined.contains(forbidden),
                "unexpected background ANSI code {forbidden} in exit art"
            );
        }
        assert!(joined.contains("█▀▀█"));
    }

    /// Writes the README screenshots from the machine's own database, with the same
    /// share-card renderer the `s` key uses. Ignored by default: it writes into the
    /// repository, and it needs a real database to read.
    ///
    /// Run it with `cargo test write_readme_screenshots -- --ignored`.
    #[test]
    #[ignore = "writes images/*.png from the machine's own database"]
    fn write_readme_screenshots() {
        use crate::ui::export::render_share_card;

        // The app refreshes a stale pricing cache in the background, which needs a
        // runtime to spawn into.
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let config = crate::config::app_config::AppConfig::load().unwrap();
            let brand = config.brand.brand().unwrap();
            let view = config.view.view();

            for (page, name, light) in [
                (Page::Overview, "overview", false),
                (Page::Models, "models", false),
                (Page::Providers, "providers", false),
                (Page::Sessions, "card", true),
            ] {
                let data = crate::db::queries::load_app_data(&no_input_options()).unwrap();
                let pricing = crate::cache::models_cache::PricingCatalog::load().unwrap();
                let theme = if light {
                    Theme::builtin_light()
                } else {
                    Theme::builtin_dark()
                };
                let app = App::new(
                    data,
                    pricing,
                    theme,
                    ZeroCostBehavior::KeepZero,
                    no_input_options(),
                    page,
                    TimeRange::All,
                    view.clone(),
                    brand.clone(),
                    None,
                );
                let buffer = app.capture_current_page_buffer().unwrap();
                let image = render_share_card(&buffer, &app.theme).unwrap();
                image.save(format!("images/{name}.png")).unwrap();
            }
        });
    }
}
