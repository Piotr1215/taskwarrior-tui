use std::{
  borrow::Borrow,
  cmp::Ordering,
  collections::{HashMap, HashSet},
  convert::TryInto,
  fs, io,
  io::{Read, Write},
  path::Path,
  sync::{Arc, Mutex, mpsc},
  time::{Duration, Instant, SystemTime},
};

use anyhow::{Context as AnyhowContext, Result, anyhow};
use chrono::{DateTime, Datelike, FixedOffset, Local, NaiveDate, NaiveDateTime, TimeZone, Timelike};
use crossterm::{
  event::{DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture},
  execute,
  style::style,
  terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use futures::SinkExt;
use log::{Level, LevelFilter, debug, error, info, log_enabled, trace, warn};
use ratatui::{
  Frame, Terminal,
  backend::{Backend, CrosstermBackend},
  layout::{Alignment, Constraint, Direction, Layout, Margin, Position, Rect},
  style::{Color, Modifier, Style},
  symbols::bar::FULL,
  text::{Line, Span, Text},
  widgets::{Block, BorderType, Borders, Clear, Gauge, LineGauge, List, ListItem, Paragraph, Tabs, Wrap},
};
use regex::Regex;
use rustyline::{At, Editor, Word, history::SearchDirection as HistoryDirection, line_buffer::LineBuffer};
use std::sync::LazyLock;
use task_hookrs::{date::Date, import::import, project::Project, status::TaskStatus, task::Task, uda::UDAValue};
use unicode_segmentation::{Graphemes, UnicodeSegmentation};
use unicode_width::UnicodeWidthStr;
use uuid::Uuid;
use versions::Versioning;

use crate::{
  action::Action,
  calendar::Calendar,
  completion::{CompletionList, get_start_word_under_cursor},
  config::{Config, TaskInfoLocation},
  datetime,
  event::{Event, KeyCode},
  help::Help,
  history::HistoryContext,
  keyconfig::KeyConfig,
  pane::{
    Pane,
    context::{ContextDetails, ContextsState},
    project::ProjectsState,
    report::ReportsState,
  },
  scrollbar::Scrollbar,
  table::{Row, Table, TableMode, TaskwarriorTuiTableState, selected_row_screen_y},
  task_report::TaskReportTable,
  ui, utils,
};

const MAX_LINE: usize = 4096;
const SYNC_CONFIRMATION_DURATION: Duration = Duration::from_secs(3);

use crate::project_tree::{has_tag, is_overview};

// Write commands whose output is discarded run with footnotes off. The project
// footnote alone makes taskwarrior load every task in the database to compute
// project completion, about 0.7s per action on a 45k-task database.
const QUIET: &str = "rc.verbose=nothing";

// Write commands that can touch several tasks, run without asking.
const NO_PROMPTS: [&str; 5] = [
  "rc.bulk=0",
  "rc.confirmation=off",
  "rc.dependency.confirmation=off",
  "rc.recurrence.confirmation=off",
  QUIET,
];

// A taskwarrior write or report export can take seconds on a large database,
// more while other processes use it. The UI loop hands both to one background
// thread instead of waiting, and that thread runs them in the order queued, so
// an export always sees every write queued before it.
enum Job {
  Write(Box<TaskWrite>),
  Export { cmd: std::process::Command },
}

// The row to select once a write has run, read from its output.
#[derive(Clone, Copy)]
enum Select {
  Nothing,
  UndoneTask,
  CreatedTask,
}

struct TaskWrite {
  label: &'static str,
  report_errors: bool,
  select: Select,
  cmd: std::process::Command,
  // Runs when `cmd` named a task by an id that no longer belongs to it.
  retry: Option<std::process::Command>,
}

impl TaskWrite {
  fn new(label: &'static str, report_errors: bool, select: Select, (cmd, retry): (std::process::Command, Option<std::process::Command>)) -> Self {
    Self {
      label,
      report_errors,
      select,
      cmd,
      retry,
    }
  }

  fn run(&mut self) -> io::Result<std::process::Output> {
    let output = self.cmd.output();
    // A filter that matches no task exits 1 and, with footnotes off, prints
    // nothing.
    let missed = matches!(&output, Ok(o) if o.status.code() == Some(1) && o.stdout.is_empty() && o.stderr.is_empty());
    match self.retry.as_mut() {
      Some(retry) if missed => retry.output(),
      _ => output,
    }
  }
}

// `seq` is the queue position of the job that produced the result.
enum JobResult {
  Write {
    seq: u64,
    label: &'static str,
    report_errors: bool,
    select: Select,
    output: io::Result<std::process::Output>,
  },
  Export {
    seq: u64,
    desc: String,
    output: io::Result<std::process::Output>,
  },
}

struct Worker {
  jobs: mpsc::Sender<(u64, Job)>,
  results: tokio::sync::mpsc::UnboundedReceiver<JobResult>,
}

impl Worker {
  fn spawn() -> Self {
    let (jobs, queue) = mpsc::channel::<(u64, Job)>();
    let (tx, results) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
      for (seq, job) in queue {
        let result = match job {
          Job::Write(mut write) => JobResult::Write {
            seq,
            output: write.run(),
            label: write.label,
            report_errors: write.report_errors,
            select: write.select,
          },
          Job::Export { mut cmd } => JobResult::Export {
            seq,
            desc: format!("{:?}", cmd),
            output: cmd.output(),
          },
        };
        if tx.send(result).is_err() {
          break;
        }
      }
    });
    Self { jobs, results }
  }
}

// Clears the screen and resets the back buffer, so the next draw repaints every
// cell. terminal.clear() would do the same, but it first queries the cursor
// position, and that query times out while the event stream is reading stdin:
// after a resize, and after a shortcut, edit or shell command hands the
// terminal back.
fn repaint_all<B: Backend>(terminal: &mut Terminal<B>) -> Result<(), B::Error> {
  let size = terminal.size()?;
  terminal.resize(Rect::new(0, 0, size.width, size.height))
}

enum Step {
  Event(Event<KeyCode>),
  Job(JobResult),
  Hangup,
  SyncTimeout,
}

// What a key does in the Linear Triage view.
#[derive(Debug, PartialEq, Eq)]
enum TriageKey {
  // Runs scripts/linear_triage.py with this action.
  Linear(&'static str),
  // The key's usual handler.
  Usual,
  // Nothing: the action does not fit an issue in triage.
  Inert,
}

// Legend keys that keep their usual shortcut in the Linear Triage view.
const TRIAGE_LEGEND_KEYS: [&str; 3] = ["1", "4", "9"];

// A footer token naming one of the numbered shortcuts 0 to 9.
fn numbered(token: &str) -> bool {
  token.len() == 1 && token.starts_with(|c: char| c.is_ascii_digit())
}

// Closing the terminal sends SIGHUP to the TUI's process group, which would
// drop writes still queued. The TUI catches it, and SIGTERM, to run them
// before it exits; queue_write starts each write in its own process group so
// one already running is not killed with the TUI's.
#[cfg(unix)]
struct Hangup {
  hangup: tokio::signal::unix::Signal,
  terminate: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Hangup {
  fn new() -> io::Result<Self> {
    use tokio::signal::unix::{SignalKind, signal};
    Ok(Self {
      hangup: signal(SignalKind::hangup())?,
      terminate: signal(SignalKind::terminate())?,
    })
  }

  async fn recv(&mut self) {
    tokio::select! {
      _ = self.hangup.recv() => {},
      _ = self.terminate.recv() => {},
    }
  }
}

#[cfg(not(unix))]
struct Hangup;

#[cfg(not(unix))]
impl Hangup {
  fn new() -> io::Result<Self> {
    Ok(Self)
  }

  async fn recv(&mut self) {
    std::future::pending::<()>().await
  }
}

static START_TIME: LazyLock<Instant> = LazyLock::new(Instant::now);
static TASKWARRIOR_VERSION_SUPPORTED: LazyLock<Versioning> = LazyLock::new(|| Versioning::new("3.0.0").unwrap());

#[derive(Debug)]
pub enum DateState {
  BeforeToday,
  EarlierToday,
  LaterToday,
  AfterToday,
  NotDue,
}

pub fn get_date_state(reference: &Date, due: usize) -> DateState {
  let now = Local::now();
  let reference = datetime::local_from_utc(reference);

  if reference.date_naive() < now.date_naive() {
    return DateState::BeforeToday;
  }

  if reference.date_naive() == now.date_naive() {
    return if reference.time() < now.time() {
      DateState::EarlierToday
    } else {
      DateState::LaterToday
    };
  }

  if reference <= now + chrono::Duration::days(due as i64) {
    DateState::AfterToday
  } else {
    DateState::NotDue
  }
}

fn get_formatted_datetime(date: &Date) -> String {
  datetime::format_taskwarrior_datetime_literal(date)
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
  let popup_layout = Layout::default()
    .direction(Direction::Vertical)
    .constraints(
      [
        Constraint::Percentage((100 - percent_y) / 2),
        Constraint::Percentage(percent_y),
        Constraint::Percentage((100 - percent_y) / 2),
      ]
      .as_ref(),
    )
    .split(r);

  Layout::default()
    .direction(Direction::Horizontal)
    .constraints(
      [
        Constraint::Percentage((100 - percent_x) / 2),
        Constraint::Percentage(percent_x),
        Constraint::Percentage((100 - percent_x) / 2),
      ]
      .as_ref(),
    )
    .split(popup_layout[1])[1]
}

// A report may relabel its description column, as `Desc`, so the column name
// decides too. The context and report menus have no columns and match on label.
// The column that takes the room the others leave. A report can relabel any
// column Title, such as the Linear Triage view's full linear_title.
fn is_description_column(header: &str, column: Option<&String>) -> bool {
  matches!(header, "Description" | "Definition" | "Title") || column.is_some_and(|c| c.split('.').next() == Some("description"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
  Tasks(Action),
  Projects,
  Timesheet,
  Calendar,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReportTab {
  Tasks,
  Projects,
  Triage,
}

impl ReportTab {
  fn from_report(report: &str) -> Self {
    match report {
      "myprojects" => Self::Projects,
      "triage" => Self::Triage,
      _ => Self::Tasks,
    }
  }

  fn default_report(self) -> &'static str {
    match self {
      Self::Tasks => "next",
      Self::Projects => "myprojects",
      Self::Triage => "triage",
    }
  }
}

// Each tab keeps its own report cursor and filter. The shared action engine
// operates only on the active tab; select_report invalidates older exports.
#[derive(Clone)]
struct ReportView {
  report: String,
  filter: String,
  selection: Option<Uuid>,
  marked: HashSet<Uuid>,
  show_info: bool,
  project_filter_before: Option<String>,
}

pub struct TaskwarriorTui {
  pub should_quit: bool,
  pub dirty: bool,
  pub task_table_state: TaskwarriorTuiTableState,
  pub current_context_filter: String,
  pub current_context: String,
  pub command: LineBuffer,
  pub filter: LineBuffer,
  pub modify: LineBuffer,
  pub tasks: Vec<Task>,
  pub all_tasks: Vec<Task>,
  pub task_details: HashMap<Uuid, String>,
  pub task_details_modified: HashMap<Uuid, Option<Date>>,
  pub marked: HashSet<Uuid>,
  // stores index of current task that is highlighted
  pub current_selection: usize,
  pub current_selection_uuid: Option<Uuid>,
  pub current_selection_id: Option<u64>,
  handoff_selected_row_y: Option<(usize, u16)>,
  selection_publisher: crate::selection_publisher::SelectionPublisher,
  pub selection_follow: bool,
  pub task_report_table: TaskReportTable,
  pub calendar_year: i32,
  pub mode: Mode,
  pub previous_mode: Option<Mode>,
  pub config: Config,
  pub task_report_info_show: bool,
  pub task_report_height: u16,
  pub task_details_scroll: u16,
  pub task_details_defaultwidth: u16,
  pub help_popup: Help,
  pub last_export: Option<SystemTime>,
  pub keyconfig: KeyConfig,
  pub terminal_width: u16,
  pub terminal_height: u16,
  pub filter_history: HistoryContext,
  pub command_history: HistoryContext,
  pub history_status: Option<String>,
  pub completion_list: CompletionList,
  pub show_completion_pane: bool,
  pub report: String,
  pub projects: ProjectsState,
  pub contexts: ContextsState,
  pub reports: ReportsState,
  pub task_version: Versioning,
  pub error: Option<String>,
  pub event_loop: crate::event::EventLoop,
  pub requires_redraw: bool,
  pub changes: utils::Changeset,
  pub projects_dirty: bool,
  pub timesheet_dirty: bool,
  pub task_info_location_override: Option<TaskInfoLocation>,
  pub task_info_location_override_width: Option<u16>,
  pub task_exe: String,
  pub timesheet_data: String,
  pub timesheet_scroll: u16,
  pub timesheet_line_count: u16,
  worker: Option<Worker>,
  job_seq: u64,
  writes_in_flight: usize,
  last_write_seq: u64,
  export_in_flight: Option<u64>,
  report_export_floor: u64,
  // A pending sync has no deadline; a successful one has a short-lived confirmation.
  sync_status: Option<(u64, String, Option<Instant>)>,
  project_filter_before: Option<String>,
  refresh_again: bool,
  // Rows removed before their write ran, keyed to the write's queue position.
  hidden_tasks: HashMap<Uuid, u64>,
  tasks_tab: Option<ReportView>,
  projects_tab: Option<ReportView>,
  triage_tab: Option<ReportView>,
  triage_tab_enabled: bool,
  project_options: crate::project_tree::ViewOptions,
  // Name of the active Projects report; R moves to the next configured one.
  project_report: String,
  project_input: Vec<Task>,
  project_zoom: Option<(crate::project_tree::ProjectGroup, Option<Uuid>)>,
  project_collapsed: bool,
  project_unsorted_count: usize,
  // Steps that moved ahead in their project's queue since the last export;
  // each keeps its marker until the cursor lands on it.
  project_jumped: HashSet<Uuid>,
  project_last_selected: Option<Uuid>,
  tab_marks_pending: Option<HashSet<Uuid>>,
}

// Extract only unquoted, whitespace-delimited sort tokens, preserving the filter text.
fn filter_sort(filter: &str) -> (String, Option<String>) {
  let mut spans = Vec::new();
  let mut start = None;
  let mut quote = None;
  let mut escaped = false;
  for (i, c) in filter.char_indices() {
    if start.is_none() && !c.is_whitespace() {
      start = Some(i);
    }
    if escaped {
      escaped = false;
    } else if c == '\\' {
      escaped = true;
    } else if let Some(q) = quote {
      if c == q {
        quote = None;
      }
    } else if c == '\'' || c == '"' {
      quote = Some(c);
    } else if c.is_whitespace()
      && let Some(begin) = start.take()
    {
      spans.push((begin, i));
    }
  }
  if let Some(begin) = start {
    spans.push((begin, filter.len()));
  }
  let mut result = String::new();
  let mut last = 0;
  let mut sort = None;
  for (begin, end) in spans {
    let token = &filter[begin..end];
    if let Some(spec) = token
      .strip_prefix("sort:")
      .filter(|spec| !spec.is_empty() && !spec.contains(['\'', '"', '\\']))
    {
      result.push_str(&filter[last..begin]);
      last = end;
      sort = Some(
        match spec {
          "created" | "date" | "entry" => "entry-",
          "oldest" => "entry+",
          other => other,
        }
        .to_string(),
      );
    }
  }
  result.push_str(&filter[last..]);
  (result.trim().to_string(), sort)
}

fn add_report_filter(task: &mut std::process::Command, report: &str, filter: &str) {
  let (filter, sort) = filter_sort(filter);
  task.arg(format!("rc.report.{report}.filter={filter}"));
  if let Some(sort) = sort {
    task.arg(format!("rc.report.{report}.sort={sort}"));
  }
}

impl TaskwarriorTui {
  fn has_triage_report(data: &str) -> bool {
    data
      .lines()
      .any(|line| matches!(line.split_whitespace().next(), Some("report.triage.columns")))
  }

  fn with_project_defaults(data: &str) -> String {
    let mut data = data.to_string();
    if !data.lines().any(|line| {
      matches!(
        line.split_whitespace().next(),
        Some("report.myprojects.filter" | "uda.taskwarrior-tui.task-report.myprojects.filter")
      )
    }) {
      data.push_str(
        "\nreport.myprojects.filter status:pending -WAITING -linear_triage ( +view or ( +work -gordon -piotr -private -backlog linear_issue_id.any: ) )\n",
      );
    }
    data
  }

  pub async fn new(report: &str, init_event_loop: bool) -> Result<Self> {
    let task_exe = std::env::var("TASKWARRIOR_TUI_TASKWARRIOR_CLI").unwrap_or_else(|_| "task".to_string());

    let output = std::process::Command::new(&task_exe)
      .arg("rc.color=off")
      .arg("rc._forcecolor=off")
      .arg("rc.defaultwidth=0")
      .arg("show")
      .output()
      .context("Unable to run `task show`.")?;

    if !output.status.success() {
      let output = std::process::Command::new(&task_exe)
        .arg("diagnostics")
        .output()
        .context("Unable to run `task diagnostics`.")?;
      return Err(anyhow!(
        "Unable to run `task show`.\n{}\n{}\nPlease check your configuration or open a issue on github.",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
      ));
    }

    let data = Self::with_project_defaults(&String::from_utf8_lossy(&output.stdout));
    let c = Config::new(&data, report)?;
    let kc = KeyConfig::new(&data)?;

    let output = std::process::Command::new(&task_exe)
      .arg("--version")
      .output()
      .context("Unable to run `task --version`")?;

    let task_version = Versioning::new(String::from_utf8_lossy(&output.stdout).trim()).context("Unable to get version string")?;

    let (w, h) = crossterm::terminal::size().unwrap_or((50, 15));

    let tick_rate = if c.uda_tick_rate > 0 {
      Some(std::time::Duration::from_millis(c.uda_tick_rate))
    } else {
      None
    };
    let event_loop = crate::event::EventLoop::new(tick_rate, init_event_loop);

    let mut app = Self {
      should_quit: false,
      dirty: true,
      task_table_state: TaskwarriorTuiTableState::default(),
      tasks: vec![],
      all_tasks: vec![],
      task_details: HashMap::new(),
      task_details_modified: HashMap::new(),
      marked: HashSet::new(),
      current_selection: 0,
      current_selection_uuid: None,
      current_selection_id: None,
      handoff_selected_row_y: None,
      selection_publisher: crate::selection_publisher::SelectionPublisher::from_environment(),
      selection_follow: true,
      current_context_filter: "".to_string(),
      current_context: "".to_string(),
      command: LineBuffer::with_capacity(MAX_LINE),
      filter: LineBuffer::with_capacity(MAX_LINE),
      modify: LineBuffer::with_capacity(MAX_LINE),
      mode: Mode::Tasks(Action::Report),
      previous_mode: None,
      task_report_height: 0,
      task_details_scroll: 0,
      task_details_defaultwidth: 0,
      task_report_info_show: c.show_info(report),
      task_info_location_override: None,
      task_info_location_override_width: None,
      config: c,
      task_report_table: TaskReportTable::new(&data, report, &task_exe)?,
      calendar_year: Local::now().year(),
      help_popup: Help::new(&kc),
      last_export: None,
      keyconfig: kc,
      terminal_width: w,
      terminal_height: h,
      filter_history: HistoryContext::new("filter.history"),
      command_history: HistoryContext::new("command.history"),
      history_status: None,
      completion_list: CompletionList::with_items(vec![]),
      show_completion_pane: false,
      report: report.to_string(),
      projects: ProjectsState::new(),
      contexts: ContextsState::new(),
      reports: ReportsState::new(),
      task_version,
      error: None,
      event_loop,
      requires_redraw: false,
      changes: utils::Changeset::default(),
      projects_dirty: true,
      timesheet_dirty: true,
      task_exe,
      timesheet_data: String::new(),
      timesheet_scroll: 0,
      timesheet_line_count: 0,
      worker: None,
      job_seq: 0,
      writes_in_flight: 0,
      last_write_seq: 0,
      export_in_flight: None,
      report_export_floor: 0,
      sync_status: None,
      project_filter_before: None,
      refresh_again: false,
      hidden_tasks: HashMap::new(),
      tasks_tab: None,
      projects_tab: None,
      triage_tab: None,
      triage_tab_enabled: Self::has_triage_report(&data),
      project_options: crate::project_tree::ViewOptions::default(),
      project_report: String::new(),
      project_input: Vec::new(),
      project_zoom: None,
      project_collapsed: false,
      project_unsorted_count: 0,
      project_jumped: HashSet::new(),
      project_last_selected: None,
      tab_marks_pending: None,
    };

    for c in app.config.filter.chars() {
      app.filter.insert(c, 1, &mut app.changes);
    }

    app.task_report_table.date_time_vague_precise = app.config.uda_task_report_date_time_vague_more_precise;
    app.apply_project_report(0);

    app.update(true).await?;

    app.filter_history.load()?;
    app.filter_history.add(app.filter.as_str());
    app.command_history.load()?;
    app.task_background();

    if app.task_version < *TASKWARRIOR_VERSION_SUPPORTED {
      app.error = Some(format!(
        "Found taskwarrior version {} but taskwarrior-tui works with taskwarrior>={}",
        app.task_version, *TASKWARRIOR_VERSION_SUPPORTED
      ));
      app.mode = Mode::Tasks(Action::Error);
    }

    Ok(app)
  }

  pub fn start_tui(&mut self) -> Result<Terminal<CrosstermBackend<std::io::Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.hide_cursor()?;
    Ok(terminal)
  }

  pub async fn resume_tui(&mut self) -> Result<()> {
    self.resume_event_loop().await?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste)?;
    enable_raw_mode()?;
    self.requires_redraw = true;
    terminal.hide_cursor()?;
    self.update_pane_title();
    Ok(())
  }

  // Scope title changes to this pane; agent identity uses separate pane options.
  fn update_pane_title(&self) {
    let Ok(pane) = std::env::var("TMUX_PANE") else { return };
    let Some(id) = pane.strip_prefix('%') else { return };
    if id.is_empty() || !id.bytes().all(|c| c.is_ascii_digit()) {
      return;
    }
    let _ = std::process::Command::new("tmux")
      .args(["select-pane", "-t", &pane, "-T", &self.report])
      .output();
  }

  pub async fn abort_event_loop(&mut self) -> Result<()> {
    self.event_loop.abort.send(())?;
    while let Some(event) = self.next().await {
      if let Event::Closed = event {
        break;
      }
    }
    Ok(())
  }

  pub async fn resume_event_loop(&mut self) -> Result<()> {
    let tick_rate = if self.config.uda_tick_rate > 0 {
      Some(std::time::Duration::from_millis(self.config.uda_tick_rate))
    } else {
      None
    };
    self.event_loop = crate::event::EventLoop::new(tick_rate, true);
    Ok(())
  }

  pub async fn pause_tui(&mut self) -> Result<()> {
    self.abort_event_loop().await?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    disable_raw_mode()?;
    execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture, DisableBracketedPaste)?;
    terminal.show_cursor()?;
    Ok(())
  }

  pub async fn next(&mut self) -> Option<Event<KeyCode>> {
    self.event_loop.rx.recv().await
  }

  pub async fn run(&mut self, terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
    if self.worker.is_none() {
      self.worker = Some(Worker::spawn());
    }
    let r = self.run_loop(terminal).await;
    // However the loop ended, writes already queued still run.
    self.wait_for_writes();
    r
  }

  async fn run_loop(&mut self, terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
    let mut hangup = Hangup::new()?;
    let mut titled_report = String::new();
    loop {
      if titled_report != self.report {
        self.update_pane_title();
        titled_report.clone_from(&self.report);
      }
      if self.requires_redraw {
        repaint_all(terminal)?;
        self.requires_redraw = false;
      }
      terminal.draw(|f| self.draw(f))?;
      let sync_deadline = self.sync_status.as_ref().and_then(|(_, _, deadline)| *deadline);
      let timeout = async {
        match sync_deadline {
          Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
          None => std::future::pending().await,
        }
      };
      tokio::pin!(timeout);
      let step = match self.worker.as_mut() {
        Some(worker) => tokio::select! {
          event = self.event_loop.rx.recv() => event.map(Step::Event),
          Some(result) = worker.results.recv() => Some(Step::Job(result)),
          () = hangup.recv() => Some(Step::Hangup),
          () = &mut timeout => Some(Step::SyncTimeout),
        },
        None => tokio::select! {
          event = self.event_loop.rx.recv() => event.map(Step::Event),
          () = &mut timeout => Some(Step::SyncTimeout),
        },
      };
      if let Some(Step::Hangup) = step {
        debug!("Hangup, exiting");
        break;
      } else if let Some(Step::Job(result)) = step {
        self.handle_job_result(result).await?;
      } else if let Some(Step::SyncTimeout) = step {
        self.expire_sync(Instant::now());
      } else if let Some(Step::Event(event)) = step {
        match event {
          Event::Input(input) => {
            debug!("Received input = {:?}", input);
            self.handle_input(input).await?;
          }
          Event::Paste(paste) => {
            debug!("Received paste of {} bytes", paste.len());
            self.handle_paste(&paste);
          }
          Event::Resize => {
            debug!("Resize event");
            repaint_all(terminal)?;
          }
          Event::Tick => {
            debug!("Tick event");
            self.update(false).await?;
          }
          Event::Closed => {
            debug!("Event loop closed");
          }
        }
      }

      if self.should_quit {
        break;
      }
    }
    Ok(())
  }

  // Hands the job back when there is no worker to run it.
  fn queue(&mut self, job: Job) -> Result<u64, Box<Job>> {
    let Some(worker) = self.worker.as_ref() else {
      return Err(Box::new(job));
    };
    let seq = self.job_seq + 1;
    worker.jobs.send((seq, job)).map_err(|e| Box::new(e.0.1))?;
    self.job_seq = seq;
    Ok(seq)
  }

  // Builds `task <before> <filter> <after>` for the given tasks. One task with
  // an id is filtered as `<id> uuid:<uuid>`, which taskwarrior answers from
  // pending tasks alone: about 35ms against 185ms for a bare UUID, which loads
  // every task in the database. The uuid: term stops an id renumbered since the
  // last export from hitting another task; the write then matches nothing, and
  // the bare UUID command returned beside it runs instead.
  fn task_command(&self, before: &[&str], uuids: &[Uuid], after: &[String]) -> (std::process::Command, Option<std::process::Command>) {
    let build = |filter: &[String]| {
      let mut cmd = std::process::Command::new(&self.task_exe);
      cmd.args(before).args(filter).args(after);
      cmd
    };
    let bare: Vec<String> = uuids.iter().map(ToString::to_string).collect();
    match uuids {
      [uuid] => match self.task_by_uuid(*uuid).and_then(|t| t.id()) {
        Some(id) if id > 0 => (build(&[id.to_string(), format!("uuid:{uuid}")]), Some(build(&bare))),
        _ => (build(&bare), None),
      },
      _ => (build(&bare), None),
    }
  }

  // Queues a taskwarrior write. Rows in `hide` leave the table at once rather
  // than after the write and the export behind it have run.
  fn queue_write(&mut self, mut write: TaskWrite, hide: &[Uuid]) {
    #[cfg(unix)]
    for cmd in std::iter::once(&mut write.cmd).chain(write.retry.as_mut()) {
      std::os::unix::process::CommandExt::process_group(cmd, 0);
    }
    match self.queue(Job::Write(Box::new(write))) {
      Ok(seq) => {
        self.writes_in_flight += 1;
        self.last_write_seq = seq;
        if !hide.is_empty() {
          for uuid in hide {
            self.hidden_tasks.insert(*uuid, seq);
          }
          self.tasks.retain(|t| !hide.contains(t.uuid()));
          self.project_input.retain(|t| !hide.contains(t.uuid()));
          self.cursor_fix();
          self.update_task_table_state();
        }
      }
      Err(job) => {
        if let Job::Write(mut write) = *job {
          let output = write.run();
          self.finish_sync(self.job_seq + 1, write.label, output.as_ref().is_ok_and(|output| output.status.success()));
          self.apply_write_result(write.label, write.report_errors, write.select, output);
        }
      }
    }
  }

  fn request_export(&mut self) {
    // An export queued after the last write already covers it; ask for one
    // more round only, for changes made outside this TUI since it was queued.
    if let Some(seq) = self.export_in_flight
      && seq > self.last_write_seq
    {
      self.refresh_again = true;
      return;
    }
    match self.queue(Job::Export { cmd: self.export_command() }) {
      Ok(seq) => self.export_in_flight = Some(seq),
      Err(_) => {
        if let Err(e) = self.export_tasks() {
          self.error = Some(e.to_string());
        }
      }
    }
  }

  fn finish_sync(&mut self, seq: u64, label: &str, success: bool) {
    if label == "Sync issue" && self.sync_status.as_ref().is_some_and(|(current, _, _)| *current == seq) {
      if success {
        if let Some((_, _, deadline)) = self.sync_status.as_mut() {
          *deadline = Some(Instant::now() + SYNC_CONFIRMATION_DURATION);
        }
      } else {
        self.sync_status = None;
      }
    }
  }

  fn expire_sync(&mut self, now: Instant) {
    if self
      .sync_status
      .as_ref()
      .is_some_and(|(_, _, deadline)| deadline.is_some_and(|deadline| now >= deadline))
    {
      self.sync_status = None;
    }
  }

  fn apply_write_result(&mut self, label: &str, report_errors: bool, select: Select, output: io::Result<std::process::Output>) {
    let error = match output {
      Ok(o) if o.status.success() => {
        self.select_written(select, &String::from_utf8_lossy(&o.stdout));
        return;
      }
      Ok(o) => format!(
        "{} failed. {}{}",
        label,
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
      ),
      Err(e) => format!("Cannot run `task {}`: {}", label, e),
    };
    warn!("{}", error);
    if report_errors {
      self.error = Some(error);
      self.mode = Mode::Tasks(Action::Error);
    }
  }

  // Runs before the export queued behind the write, so that export lands on
  // the row picked here.
  fn select_written(&mut self, select: Select, stdout: &str) {
    match select {
      Select::Nothing => {}
      Select::UndoneTask => {
        let re = Regex::new(r"(?P<task_uuid>[a-fA-F0-9]{8}-[a-fA-F0-9]{4}-[a-fA-F0-9]{4}-[a-fA-F0-9]{4}-[a-fA-F0-9]{12})").unwrap();
        if let Some(caps) = re.captures(stdout)
          && let Ok(uuid) = Uuid::parse_str(&caps["task_uuid"])
        {
          self.current_selection_uuid = Some(uuid);
        }
      }
      Select::CreatedTask => {
        let re = Regex::new(r"Created task (?P<task_id>\d+)\.").unwrap();
        if self.config.uda_task_report_jump_to_task_on_add
          && let Some(caps) = re.captures(stdout)
        {
          self.current_selection_id = Some(caps["task_id"].parse::<u64>().unwrap_or_default());
        }
      }
    }
  }

  // Applies a worker result without awaiting, so wait_for_writes can use it.
  // Returns true when the tasks table was reloaded.
  fn apply_job_result(&mut self, result: JobResult) -> bool {
    match result {
      JobResult::Write {
        seq,
        label,
        report_errors,
        select,
        output,
      } => {
        self.writes_in_flight = self.writes_in_flight.saturating_sub(1);
        self.finish_sync(seq, label, output.as_ref().is_ok_and(|output| output.status.success()));
        self.apply_write_result(
          label,
          report_errors,
          if seq >= self.report_export_floor { select } else { Select::Nothing },
          output,
        );
        false
      }
      JobResult::Export { seq, desc, output } => {
        if seq < self.report_export_floor {
          return false;
        }
        if self.export_in_flight == Some(seq) {
          self.export_in_flight = None;
        }
        // Writes queued before this export are in its output, so their rows
        // no longer need hiding.
        self.hidden_tasks.retain(|_, write| *write > seq);
        match output {
          Ok(output) => {
            if (self.selection_follow || self.report == "myprojects") && self.current_selection_uuid.is_none() && self.current_selection_id.is_none()
            {
              self.current_selection_uuid = self.task_current().map(|task| *task.uuid());
            }
            self.selection_follow = true;
            self.apply_export(&desc, &output);
            self.update_tags();
            self.task_details.clear();
            self.task_details_modified.clear();
            self.last_export = Some(std::time::SystemTime::now());
            self.cursor_fix();
            self.selection_fix();
            self.update_task_table_state();
          }
          Err(e) => self.error = Some(format!("Cannot run `{}`: {}", desc, e)),
        }
        true
      }
    }
  }

  async fn handle_job_result(&mut self, result: JobResult) -> Result<()> {
    if self.apply_job_result(result) {
      if self.task_report_info_show {
        self.update_task_details().await?;
      }
      if self.refresh_again && self.export_in_flight.is_none() {
        self.refresh_again = false;
        self.update(true).await?;
      }
    }
    Ok(())
  }

  // Blocks until every queued write has run. Edit, shortcuts and shell
  // commands call this first so they never overtake a write still in the
  // queue; writes keep their order in the queue itself.
  fn wait_for_writes(&mut self) {
    while self.writes_in_flight > 0 {
      let Some(worker) = self.worker.as_mut() else {
        return;
      };
      match worker.results.try_recv() {
        Ok(result) => {
          self.apply_job_result(result);
        }
        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(5)),
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
          self.writes_in_flight = 0;
        }
      }
    }
  }

  pub fn reset_command(&mut self) {
    self.command.update("", 0, &mut self.changes)
  }

  fn insert_text(linebuffer: &mut LineBuffer, text: &str, changes: &mut utils::Changeset) {
    for c in text.chars() {
      linebuffer.insert(c, 1, changes);
    }
  }

  fn handle_paste(&mut self, text: &str) {
    if text.is_empty() {
      return;
    }

    match self.mode {
      Mode::Tasks(Action::Add | Action::Annotate | Action::Log) => {
        self.command_history.reset();
        Self::insert_text(&mut self.command, text, &mut self.changes);
        self.update_input_for_completion();
      }
      Mode::Tasks(Action::Modify) => {
        self.command_history.reset();
        Self::insert_text(&mut self.modify, text, &mut self.changes);
        self.update_input_for_completion();
      }
      Mode::Tasks(Action::Filter) => {
        self.filter_history.reset();
        Self::insert_text(&mut self.filter, text, &mut self.changes);
        self.update_input_for_completion();
      }
      Mode::Tasks(Action::Subprocess | Action::Jump) => {
        Self::insert_text(&mut self.command, text, &mut self.changes);
      }
      Mode::Tasks(Action::ContextMenu) => {
        self.contexts.search.push_str(text);
        self.contexts.table_state.select(Some(0));
      }
      Mode::Tasks(Action::ReportMenu) => {
        self.reports.search.push_str(text);
        self.reports.table_state.select(Some(0));
      }
      _ => {}
    }
  }

  pub fn get_context(&mut self) -> Result<()> {
    if let Some(context) = self.config.uda_report_contexts.get(&self.report) {
      self.current_context.clone_from(context);
      if context == "none" || context.is_empty() {
        self.current_context_filter.clear();
        return Ok(());
      }
      let data = Self::task_show_output(&self.task_exe)?;
      self.current_context_filter = Config::report_context_filter(&data, context);
      return Ok(());
    }
    let output = std::process::Command::new(&self.task_exe).arg("_get").arg("rc.context").output()?;
    self.current_context = String::from_utf8_lossy(&output.stdout).to_string();
    self.current_context = self.current_context.strip_suffix('\n').unwrap_or("").to_string();

    // support new format for context
    let output = std::process::Command::new(&self.task_exe)
      .arg("_get")
      .arg(format!("rc.context.{}.read", self.current_context))
      .output()?;
    self.current_context_filter = String::from_utf8_lossy(&output.stdout).to_string();
    self.current_context_filter = self.current_context_filter.strip_suffix('\n').unwrap_or("").to_string();

    // If new format is not used, check if old format is used
    if self.current_context_filter.is_empty() {
      let output = std::process::Command::new(&self.task_exe)
        .arg("_get")
        .arg(format!("rc.context.{}", self.current_context))
        .output()?;
      self.current_context_filter = String::from_utf8_lossy(&output.stdout).to_string();
      self.current_context_filter = self.current_context_filter.strip_suffix('\n').unwrap_or("").to_string();
    }
    Ok(())
  }

  pub fn draw(&mut self, f: &mut Frame) {
    let rect = f.area();
    self.terminal_width = rect.width;
    self.terminal_height = rect.height;
    self.mark_project_row_seen();

    let chunks = Layout::default()
      .direction(Direction::Vertical)
      .constraints([Constraint::Length(1), Constraint::Min(0)])
      .split(f.area());

    let tab_layout = chunks[0];
    let main_layout = chunks[1];

    self.draw_tabs(f, tab_layout);
    match self.mode {
      Mode::Tasks(action) => self.draw_task(f, main_layout, action),
      Mode::Projects => self.draw_projects(f, main_layout),
      Mode::Timesheet | Mode::Calendar => {
        let areas = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(main_layout);
        if self.mode == Mode::Timesheet {
          self.draw_timesheet(f, areas[0]);
        } else {
          self.draw_calendar(f, areas[0]);
        }
        self.draw_shortcut_footer(f, areas[1]);
      }
    }
  }

  // A moved step loses its marker once the cursor lands on it, before the
  // title counts the rest.
  fn mark_project_row_seen(&mut self) {
    let selected = self.tasks.get(self.current_selection).map(|task| *task.uuid());
    if self.report == "myprojects" && selected != self.project_last_selected {
      if let Some(uuid) = selected {
        self.project_jumped.remove(&uuid);
      }
      self.project_last_selected = selected;
    }
  }

  fn draw_tabs(&self, f: &mut Frame, layout: Rect) {
    let mut titles = vec!["Tasks", "Projects"];
    if self.triage_tab_enabled {
      titles.push("Linear Triage");
    }
    titles.extend(["Timesheet", "Calendar"]);
    let tab_names: Vec<_> = titles.into_iter().map(Line::from).collect();
    let report_tab_count = 2 + usize::from(self.triage_tab_enabled);
    let selected_tab = match self.mode {
      Mode::Tasks(_) if self.report == "myprojects" => 1,
      Mode::Tasks(_) if self.report == "triage" && self.triage_tab_enabled => 2,
      Mode::Tasks(_) => 0,
      Mode::Projects => 1,
      Mode::Timesheet => report_tab_count,
      Mode::Calendar => report_tab_count + 1,
    };
    let navbar_block = Block::default().style(self.config.uda_style_navbar);
    let workspace = match &self.project_zoom {
      Some((crate::project_tree::ProjectGroup::Named(name), _)) if self.report == "myprojects" => format!("zoom: {name}"),
      Some((crate::project_tree::ProjectGroup::Unsorted, _)) if self.report == "myprojects" => "zoom: Unsorted".to_string(),
      _ if self.report == "myprojects" => "project workspace".to_string(),
      _ => self.report.clone(),
    };
    let workspace = match self.project_jumped.len() {
      n if n > 0 && self.report == "myprojects" => format!("{workspace} ↑{n} moved up"),
      _ => workspace,
    };
    let context = Line::from(vec![
      Span::from(workspace),
      Span::from(" "),
      Span::from("["),
      Span::from(if self.current_context.is_empty() {
        "none"
      } else {
        &self.current_context
      }),
      Span::from("]"),
    ]);
    let tabs = Tabs::new(tab_names)
      .block(navbar_block.clone())
      .select(selected_tab)
      .divider(" ")
      .highlight_style(Style::default().add_modifier(Modifier::BOLD));
    let rects = Layout::default()
      .direction(Direction::Horizontal)
      .constraints([Constraint::Min(0), Constraint::Length(context.width() as u16)])
      .split(layout);

    f.render_widget(tabs, rects[0]);
    f.render_widget(Paragraph::new(Text::from(context)).block(navbar_block), rects[1]);
  }

  pub fn draw_debug(&mut self, f: &mut Frame) {
    let area = centered_rect(50, 50, f.area());
    f.render_widget(Clear, area);
    let t = format!("{}", self.current_selection);
    let p = Paragraph::new(Text::from(t)).block(Block::default().borders(Borders::ALL).border_type(BorderType::Rounded));
    f.render_widget(p, area);
  }

  pub fn draw_projects(&mut self, f: &mut Frame, rect: Rect) {
    let data = self.projects.data.clone();
    let p = Paragraph::new(Text::from(&data[..]));
    f.render_widget(p, rect);
  }

  pub fn update_timesheet(&mut self) -> Result<()> {
    let output = std::process::Command::new(&self.task_exe)
      .arg("rc.color=off")
      .arg("rc._forcecolor=off")
      .arg("rc.verbose=nothing")
      .arg(format!("rc.defaultwidth={}", self.terminal_width))
      .arg("timesheet")
      .output()
      .context("Unable to run `task timesheet`")?;
    self.timesheet_data = String::from_utf8_lossy(&output.stdout).into_owned();
    self.timesheet_line_count = self.timesheet_data.lines().count() as u16;
    // Scroll to end so the most recent week is visible by default.
    self.timesheet_scroll = self.timesheet_line_count.saturating_sub(self.terminal_height);
    Ok(())
  }

  fn styled_timesheet_lines(&self) -> Vec<Line<'static>> {
    let style_header = self.config.color.get("color.label").copied().unwrap_or_default();
    let style_completed = self.config.color.get("color.completed").copied().unwrap_or_default();
    let style_active = self.config.color.get("color.active").copied().unwrap_or_default();
    let style_alternate = self.config.color.get("color.alternate").copied().unwrap_or_default();
    let style_footnote = self.config.color.get("color.footnote").copied().unwrap_or_default();

    // Regex to detect the summary footer line: "N completed, N started."
    let summary_re = regex::Regex::new(r"^\d+ \w+").unwrap();

    let mut lines: Vec<Line> = Vec::new();
    let mut seen_header = false;
    let mut week_index: usize = 0;
    // Track the action style of the last task row so continuation lines match it.
    let mut last_action_style = Style::default();

    for line in self.timesheet_data.lines() {
      let trimmed = line.trim();

      // Detect the start of a new week block: lines like "W9 ...", "W10 ...", etc.
      let is_week_header = trimmed.starts_with('W') && trimmed.len() > 1 && trimmed.chars().nth(1).is_some_and(|c| c.is_ascii_digit());

      let style = if !seen_header && (trimmed.starts_with("Wk") || trimmed.starts_with("---")) {
        // Column header and separator lines
        if !trimmed.starts_with("---") {
          seen_header = true;
        }
        style_header
      } else if is_week_header {
        week_index += 1;
        let base = if week_index.is_multiple_of(2) {
          style_alternate
        } else {
          Style::default()
        };
        if trimmed.contains("Completed") {
          let s = base.patch(style_completed);
          last_action_style = s;
          s
        } else if trimmed.contains("Started") {
          let s = base.patch(style_active);
          last_action_style = s;
          s
        } else {
          last_action_style = base;
          base
        }
      } else if trimmed.is_empty() {
        // Blank separator between weeks — no style
        Style::default()
      } else if summary_re.is_match(trimmed) {
        style_footnote
      } else if trimmed.contains("Completed") {
        let base = if week_index.is_multiple_of(2) {
          style_alternate
        } else {
          Style::default()
        };
        let s = base.patch(style_completed);
        last_action_style = s;
        s
      } else if trimmed.contains("Started") {
        let base = if week_index.is_multiple_of(2) {
          style_alternate
        } else {
          Style::default()
        };
        let s = base.patch(style_active);
        last_action_style = s;
        s
      } else {
        // Continuation lines and non-action rows — inherit the style of the parent row.
        last_action_style
      };

      lines.push(Line::styled(line.to_string(), style));
    }

    lines
  }

  pub fn draw_timesheet(&mut self, f: &mut Frame, rect: Rect) {
    let p = Paragraph::new(Text::from(self.styled_timesheet_lines())).scroll((self.timesheet_scroll, 0));
    f.render_widget(p, rect);
  }

  fn style_for_project(&self, project: &[String]) -> Style {
    let virtual_tag_names_in_precedence = &self.config.rule_precedence_color;
    let mut style = Style::default();
    for tag_name in virtual_tag_names_in_precedence.iter().rev() {
      if tag_name.as_str() == "project." {
        let s = self
          .config
          .color
          .get(&format!("color.project.{}", project[0]))
          .copied()
          .unwrap_or_default();
        style = style.patch(s);
      }
    }
    style
  }

  pub fn draw_calendar(&mut self, f: &mut Frame, layout: Rect) {
    let mut c = Calendar::default()
      .today_style(self.config.uda_style_calendar_today)
      .year(self.calendar_year)
      .date_style(self.get_dates_with_styles())
      .months_per_row(self.config.uda_calendar_months_per_row)
      .start_on_monday(self.config.weekstart);
    c.title_background_color = self.config.uda_style_calendar_title.bg.unwrap_or(Color::Reset);
    f.render_widget(c, layout);
  }

  fn task_info_location(&mut self, width: u16) -> TaskInfoLocation {
    if self.config.uda_task_report_info_location == TaskInfoLocation::Auto
      && self.task_info_location_override_width.is_some()
      && self.task_info_location_override_width != Some(width)
    {
      self.task_info_location_override = None;
      self.task_info_location_override_width = None;
    }

    self
      .task_info_location_override
      .unwrap_or(self.config.uda_task_report_info_location)
      .resolve(width)
  }

  fn toggle_task_info_location(&mut self) {
    let next = match self.task_info_location(self.terminal_width) {
      TaskInfoLocation::Bottom => TaskInfoLocation::Right,
      TaskInfoLocation::Right => TaskInfoLocation::Bottom,
      TaskInfoLocation::Auto => unreachable!("task info location should always resolve to bottom or right"),
    };

    if self.config.uda_task_report_info_location == TaskInfoLocation::Auto {
      if self.task_info_location_override_width == Some(self.terminal_width) {
        self.task_info_location_override = None;
        self.task_info_location_override_width = None;
      } else {
        self.task_info_location_override = Some(next);
        self.task_info_location_override_width = Some(self.terminal_width);
      }
    } else if self.config.uda_task_report_info_location == next {
      self.task_info_location_override = None;
      self.task_info_location_override_width = None;
    } else {
      self.task_info_location_override = Some(next);
      self.task_info_location_override_width = None;
    }
  }

  pub fn draw_task(&mut self, f: &mut Frame, layout: Rect, action: Action) {
    let footer_height = if self.report == "myprojects" && action == Action::Report { 1 } else { 2 };
    let rects = Layout::default()
      .direction(Direction::Vertical)
      .constraints([Constraint::Min(0), Constraint::Length(footer_height)].as_ref())
      .split(layout);

    // render task report and task details if required
    if self.task_report_info_show {
      let direction = match self.task_info_location(rects[0].width) {
        TaskInfoLocation::Bottom => Direction::Vertical,
        TaskInfoLocation::Right => Direction::Horizontal,
        TaskInfoLocation::Auto => unreachable!("task info location should always resolve to bottom or right"),
      };
      let split_task_layout = Layout::default()
        .direction(direction)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)].as_ref())
        .split(rects[0]);

      self.task_report_height = split_task_layout[0].height.saturating_sub(1);
      self.draw_task_report(f, split_task_layout[0]);
      self.draw_task_details(f, split_task_layout[1]);
    } else {
      self.task_report_height = rects[0].height.saturating_sub(1);
      self.draw_task_report(f, rects[0]);
    }

    // calculate selected tasks
    let selected = self.current_selection;
    let task_ids = if self.tasks.is_empty() {
      vec!["0".to_string()]
    } else {
      match self.task_table_state.mode() {
        TableMode::SingleSelection => vec![self.tasks.get(selected).and_then(|task| task.id()).unwrap_or_default().to_string()],
        TableMode::MultipleSelection => {
          let mut tids = vec![];
          for uuid in &self.marked {
            if let Some(t) = self.task_by_uuid(*uuid) {
              tids.push(t.id().unwrap_or_default().to_string());
            }
          }
          tids
        }
      }
    };

    // render task mode
    self.handle_task_mode_action(f, &rects, &task_ids, action);
  }

  fn handle_task_mode_action(&mut self, f: &mut Frame, rects: &[Rect], task_ids: &[String], action: Action) {
    match action {
      Action::Error => {
        self.draw_command(
          f,
          rects[1],
          "Press any key to continue.",
          (Span::styled("Error", Style::default().add_modifier(Modifier::BOLD)), None),
          0,
          false,
          self.error.clone(),
          None,
        );
        let text = self.error.clone().unwrap_or_else(|| "Unknown error.".to_string());
        let title = vec![Span::styled("Error", Style::default().add_modifier(Modifier::BOLD))];
        let rect = centered_rect(90, 60, f.area());
        f.render_widget(Clear, rect);
        let p = Paragraph::new(Text::from(text))
          .block(Block::default().borders(Borders::ALL).border_type(BorderType::Rounded).title(title))
          .wrap(Wrap { trim: true });
        f.render_widget(p, rect);
        // draw error pop up
        let rects = Layout::default()
          .direction(Direction::Vertical)
          .constraints([Constraint::Min(0)].as_ref())
          .split(f.area());
      }
      Action::Report => {
        // reset error when entering Action::Report
        self.previous_mode = None;
        self.error = None;
        if self.report == "myprojects" {
          f.render_widget(
            Paragraph::new(self.shortcut_legend_line(rects[1].width)).style(self.config.uda_style_command),
            rects[1],
          );
          return;
        }
        let position = Self::get_position(&self.command);
        self.draw_command(
          f,
          rects[1],
          self.filter.as_str(),
          (Span::raw(self.report.clone()), self.history_status.as_ref().map(Span::raw)),
          Self::get_position(&self.filter),
          false,
          self.error.clone(),
          None,
        );
        let footer = Rect {
          height: rects[1].height.min(1),
          ..rects[1]
        };
        self.draw_shortcut_footer(f, footer);
      }
      Action::Jump => {
        let position = Self::get_position(&self.command);
        self.draw_command(
          f,
          rects[1],
          self.command.as_str(),
          (Span::styled("Jump to Task", Style::default().add_modifier(Modifier::BOLD)), None),
          position,
          true,
          self.error.clone(),
          None,
        );
      }
      Action::Filter => {
        let position = Self::get_position(&self.filter);
        if self.show_completion_pane {
          self.draw_completion_pop_up(f, rects[1], position);
        }
        let ghost = if !self.show_completion_pane {
          self.completion_list.ghost_text()
        } else {
          None
        };
        self.draw_command(
          f,
          rects[1],
          self.filter.as_str(),
          (
            Span::styled(self.report.clone(), Style::default().add_modifier(Modifier::BOLD)),
            self
              .history_status
              .as_ref()
              .map(|s| Span::styled(s, Style::default().add_modifier(Modifier::BOLD))),
          ),
          position,
          true,
          self.error.clone(),
          ghost.as_deref(),
        );
      }
      Action::Log => {
        if self.config.uda_auto_insert_double_quotes_on_log && self.command.is_empty() {
          self.command.update(r#""""#, 1, &mut self.changes);
        };
        let position = Self::get_position(&self.command);
        if self.show_completion_pane {
          self.draw_completion_pop_up(f, rects[1], position);
        }
        let ghost = if !self.show_completion_pane {
          self.completion_list.ghost_text()
        } else {
          None
        };
        self.draw_command(
          f,
          rects[1],
          self.command.as_str(),
          (
            Span::styled("Log Task", Style::default().add_modifier(Modifier::BOLD)),
            self
              .history_status
              .as_ref()
              .map(|s| Span::styled(s, Style::default().add_modifier(Modifier::BOLD))),
          ),
          position,
          true,
          self.error.clone(),
          ghost.as_deref(),
        );
      }
      Action::Subprocess => {
        let position = Self::get_position(&self.command);
        self.draw_command(
          f,
          rects[1],
          self.command.as_str(),
          (Span::styled("Shell Command", Style::default().add_modifier(Modifier::BOLD)), None),
          position,
          true,
          self.error.clone(),
          None,
        );
      }
      Action::Modify => {
        let position = Self::get_position(&self.modify);
        if self.show_completion_pane {
          self.draw_completion_pop_up(f, rects[1], position);
        }
        let ghost = if !self.show_completion_pane {
          self.completion_list.ghost_text()
        } else {
          None
        };
        let label = if task_ids.len() > 1 {
          format!("Modify Tasks {}", task_ids.join(","))
        } else {
          format!("Modify Task {}", task_ids.join(","))
        };
        self.draw_command(
          f,
          rects[1],
          self.modify.as_str(),
          (
            Span::styled(label, Style::default().add_modifier(Modifier::BOLD)),
            self
              .history_status
              .as_ref()
              .map(|s| Span::styled(s, Style::default().add_modifier(Modifier::BOLD))),
          ),
          position,
          true,
          self.error.clone(),
          ghost.as_deref(),
        );
      }
      Action::Annotate => {
        if self.config.uda_auto_insert_double_quotes_on_annotate && self.command.is_empty() {
          self.command.update(r#""""#, 1, &mut self.changes);
        };
        let position = Self::get_position(&self.command);
        if self.show_completion_pane {
          self.draw_completion_pop_up(f, rects[1], position);
        }
        let ghost = if !self.show_completion_pane {
          self.completion_list.ghost_text()
        } else {
          None
        };
        let label = if task_ids.len() > 1 {
          format!("Annotate Tasks {}", task_ids.join(","))
        } else {
          format!("Annotate Task {}", task_ids.join(","))
        };
        self.draw_command(
          f,
          rects[1],
          self.command.as_str(),
          (
            Span::styled(label, Style::default().add_modifier(Modifier::BOLD)),
            self
              .history_status
              .as_ref()
              .map(|s| Span::styled(s, Style::default().add_modifier(Modifier::BOLD))),
          ),
          position,
          true,
          self.error.clone(),
          ghost.as_deref(),
        );
      }
      Action::Add => {
        if self.config.uda_auto_insert_double_quotes_on_add && self.command.is_empty() {
          self.command.update(r#""""#, 1, &mut self.changes);
        };
        let position = Self::get_position(&self.command);
        if self.show_completion_pane {
          self.draw_completion_pop_up(f, rects[1], position);
        }
        let ghost = if !self.show_completion_pane {
          self.completion_list.ghost_text()
        } else {
          None
        };
        self.draw_command(
          f,
          rects[1],
          self.command.as_str(),
          (
            Span::styled("Add Task", Style::default().add_modifier(Modifier::BOLD)),
            self
              .history_status
              .as_ref()
              .map(|s| Span::styled(s, Style::default().add_modifier(Modifier::BOLD))),
          ),
          position,
          true,
          self.error.clone(),
          ghost.as_deref(),
        );
      }
      Action::HelpPopup => {
        self.draw_command(
          f,
          rects[1],
          self.filter.as_str(),
          (self.report.clone().into(), None),
          Self::get_position(&self.filter),
          false,
          self.error.clone(),
          None,
        );
        self.draw_help_popup(f, 80, 90);
      }
      Action::ContextMenu => {
        self.draw_command(
          f,
          rects[1],
          self.filter.as_str(),
          (self.report.clone().into(), None),
          Self::get_position(&self.filter),
          false,
          self.error.clone(),
          None,
        );
        self.draw_context_menu(f, 80, 50);
      }
      Action::ReportMenu => {
        self.draw_command(
          f,
          rects[1],
          self.filter.as_str(),
          (self.report.clone().into(), None),
          Self::get_position(&self.filter),
          false,
          self.error.clone(),
          None,
        );
        self.draw_report_menu(f, 80, 50);
      }
      Action::DonePrompt => {
        let label = if task_ids.len() > 1 {
          format!("Done Tasks {}?", task_ids.join(","))
        } else {
          format!("Done Task {}?", task_ids.join(","))
        };
        let x = match self.keyconfig.done {
          KeyCode::Char(c) => c.to_string(),
          _ => "Enter".to_string(),
        };
        let q = match self.keyconfig.quit {
          KeyCode::Char(c) => c.to_string(),
          _ => "Esc".to_string(),
        };
        self.draw_command(
          f,
          rects[1],
          &format!("Press <{}> to confirm or <{}> to abort.", x, q),
          (Span::styled(label, Style::default().add_modifier(Modifier::BOLD)), None),
          0,
          false,
          self.error.clone(),
          None,
        );
      }
      Action::DeletePrompt => {
        let label = if task_ids.len() > 1 {
          format!("Delete Tasks {}?", task_ids.join(","))
        } else {
          format!("Delete Task {}?", task_ids.join(","))
        };
        let x = match self.keyconfig.delete {
          KeyCode::Char(c) => c.to_string(),
          _ => "Enter".to_string(),
        };
        let q = match self.keyconfig.quit {
          KeyCode::Char(c) => c.to_string(),
          _ => "Esc".to_string(),
        };
        self.draw_command(
          f,
          rects[1],
          &format!("Press <{}> to confirm or <{}> to abort.", x, q),
          (Span::styled(label, Style::default().add_modifier(Modifier::BOLD)), None),
          0,
          false,
          self.error.clone(),
          None,
        );
      }
      Action::UndoPrompt => {
        let label = "Run `task undo`?";
        let k = match self.keyconfig.undo {
          KeyCode::Char(c) => c.to_string(),
          _ => "Enter".to_string(),
        };
        let q = match self.keyconfig.quit {
          KeyCode::Char(c) => c.to_string(),
          _ => "Esc".to_string(),
        };
        self.draw_command(
          f,
          rects[1],
          &format!("Press <{}> to confirm or <{}> to abort.", k, q),
          (Span::styled(label, Style::default().add_modifier(Modifier::BOLD)), None),
          0,
          false,
          self.error.clone(),
          None,
        );
      }
    }
  }

  pub fn get_dates_with_styles(&self) -> Vec<(chrono::NaiveDate, Style)> {
    if !self.tasks.is_empty() {
      let tasks = &self.tasks;
      tasks
        .iter()
        .filter_map(|t| t.due().map(|d| (d.clone(), self.style_for_task(t))))
        .map(|(d, t)| (datetime::local_from_utc(&d).date_naive(), t))
        .collect()
    } else {
      vec![]
    }
  }

  pub fn get_position(lb: &LineBuffer) -> usize {
    utils::display_width(&lb.as_str()[..lb.pos()])
  }

  fn draw_help_popup(&mut self, f: &mut Frame, percent_x: u16, percent_y: u16) {
    let area = centered_rect(percent_x, percent_y, f.area());
    f.render_widget(Clear, area);

    let chunks = Layout::default()
      .constraints([Constraint::Max(area.height - 1), Constraint::Max(1)].as_ref())
      .margin(0)
      .split(area);

    self.help_popup.scroll = std::cmp::min(
      self.help_popup.scroll,
      (self.help_popup.text_height as u16).saturating_sub(chunks[0].height - 3),
    );

    let ratio = ((self.help_popup.scroll + chunks[0].height) as f64 / self.help_popup.text_height as f64).min(1.0);

    let gauge = LineGauge::default()
      .block(Block::default())
      .filled_style(self.config.uda_style_help_gauge)
      .ratio(ratio);

    f.render_widget(gauge, chunks[1]);
    f.render_widget(&self.help_popup, chunks[0]);
  }

  fn draw_context_menu(&mut self, f: &mut Frame, percent_x: u16, percent_y: u16) {
    let area = centered_rect(percent_x, percent_y, f.area());
    f.render_widget(Clear, area.inner(Margin { vertical: 0, horizontal: 0 }));

    // Split the popup: 1 row for search bar, remainder for the table.
    let chunks = Layout::default()
      .direction(Direction::Vertical)
      .constraints([Constraint::Length(3), Constraint::Min(0)])
      .split(area);

    // --- Search bar ---
    let search_text = format!(" {}", self.contexts.search);
    let cursor_x = chunks[0].x + 2 + self.contexts.search.len() as u16;
    let cursor_y = chunks[0].y + 1;
    f.render_widget(
      Paragraph::new(search_text).block(
        Block::default()
          .borders(Borders::ALL)
          .border_type(BorderType::Rounded)
          .title(Span::styled("Context  (type to filter)", Style::default().add_modifier(Modifier::BOLD))),
      ),
      chunks[0],
    );
    f.set_cursor_position(Position {
      x: cursor_x.min(chunks[0].x + chunks[0].width.saturating_sub(2)),
      y: cursor_y,
    });

    // --- Filtered table ---
    let indices = self.contexts.filtered_indices();
    let selected_filtered = self.contexts.table_state.current_selection().unwrap_or(0);

    let headers = ["Name", "Definition", "Active"];
    let filtered_rows: Vec<Vec<String>> = indices
      .iter()
      .map(|&ri| {
        let r = &self.contexts.rows[ri];
        vec![r.name.clone(), r.definition.clone(), r.active.clone()]
      })
      .collect();

    let maximum_column_width = chunks[1].width;
    let widths = Self::calculate_widths(
      &self.config,
      &filtered_rows,
      &headers.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
      &[],
      maximum_column_width,
    );
    let constraints: Vec<Constraint> = widths
      .iter()
      .map(|w| Constraint::Length((*w).try_into().unwrap_or(maximum_column_width)))
      .collect();

    let mut highlight_style = Style::default();
    let rows: Vec<Row<std::slice::Iter<String>>> = filtered_rows
      .iter()
      .enumerate()
      .map(|(fi, row)| {
        let ri = indices[fi];
        let mut style = Style::default();
        if self.contexts.rows[ri].active == "yes" {
          style = self.config.uda_style_context_active;
        }
        if fi == selected_filtered {
          highlight_style = style;
        }
        Row::StyledData(row.iter(), style)
      })
      .collect();

    let highlight_style = highlight_style.add_modifier(Modifier::BOLD);
    let t = Table::new(headers.iter(), rows.into_iter())
      .block(Block::default().borders(Borders::ALL).border_type(BorderType::Rounded))
      .header_style(
        self
          .config
          .color
          .get("color.label")
          .copied()
          .unwrap_or_default()
          .add_modifier(Modifier::UNDERLINED),
      )
      .highlight_style(highlight_style)
      .highlight_symbol(&self.config.uda_selection_indicator)
      .widths(&constraints);

    f.render_stateful_widget(t, chunks[1], &mut self.contexts.table_state);
  }

  fn draw_report_menu(&mut self, f: &mut Frame, percent_x: u16, percent_y: u16) {
    let area = centered_rect(percent_x, percent_y, f.area());
    f.render_widget(Clear, area.inner(Margin { vertical: 0, horizontal: 0 }));

    // Split the popup: 1 row for search bar, remainder for the table.
    let chunks = Layout::default()
      .direction(Direction::Vertical)
      .constraints([Constraint::Length(3), Constraint::Min(0)])
      .split(area);

    // --- Search bar ---
    let search_text = format!(" {}", self.reports.search);
    let cursor_x = chunks[0].x + 2 + self.reports.search.len() as u16;
    let cursor_y = chunks[0].y + 1;
    f.render_widget(
      Paragraph::new(search_text).block(
        Block::default()
          .borders(Borders::ALL)
          .border_type(BorderType::Rounded)
          .title(Span::styled(
            "Report  (type to filter, 1-9 to select)",
            Style::default().add_modifier(Modifier::BOLD),
          )),
      ),
      chunks[0],
    );
    f.set_cursor_position(Position {
      x: cursor_x.min(chunks[0].x + chunks[0].width.saturating_sub(2)),
      y: cursor_y,
    });

    // --- Filtered table ---
    let indices = self.reports.filtered_indices();
    let selected_filtered = self.reports.table_state.current_selection().unwrap_or(0);

    let headers = ["Name", "Filter", "Active"];
    let filtered_rows: Vec<Vec<String>> = indices
      .iter()
      .enumerate()
      .map(|(index, &ri)| {
        let r = &self.reports.rows[ri];
        vec![format!("{}. {}", index + 1, r.name), r.filter.clone(), r.active.clone()]
      })
      .collect();

    let maximum_column_width = chunks[1].width;
    let widths = Self::calculate_widths(
      &self.config,
      &filtered_rows,
      &headers.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
      &[],
      maximum_column_width,
    );
    let constraints: Vec<Constraint> = widths
      .iter()
      .map(|w| Constraint::Length((*w).try_into().unwrap_or(maximum_column_width)))
      .collect();

    let mut highlight_style = Style::default();
    let rows: Vec<Row<std::slice::Iter<String>>> = filtered_rows
      .iter()
      .enumerate()
      .map(|(fi, row)| {
        let ri = indices[fi];
        let mut style = Style::default();
        if self.reports.rows[ri].active == "yes" {
          style = self.config.uda_style_report_menu_active;
        }
        if fi == selected_filtered {
          highlight_style = style;
        }
        Row::StyledData(row.iter(), style)
      })
      .collect();

    let highlight_style = highlight_style.add_modifier(Modifier::BOLD);
    let t = Table::new(headers.iter(), rows.into_iter())
      .block(Block::default().borders(Borders::ALL).border_type(BorderType::Rounded))
      .header_style(
        self
          .config
          .color
          .get("color.label")
          .copied()
          .unwrap_or_default()
          .add_modifier(Modifier::UNDERLINED),
      )
      .highlight_style(highlight_style)
      .highlight_symbol(&self.config.uda_selection_indicator)
      .widths(&constraints);

    f.render_stateful_widget(t, chunks[1], &mut self.reports.table_state);
  }

  fn draw_completion_pop_up(&mut self, f: &mut Frame, rect: Rect, cursor_position: usize) {
    if self.completion_list.candidates().is_empty() {
      self.show_completion_pane = false;
      return;
    }
    // Iterate through all elements in the `items` app and append some debug text to it.
    let items: Vec<ListItem> = self
      .completion_list
      .candidates()
      .iter()
      .map(|p| {
        let lines = vec![Line::from(vec![
          Span::styled(p.3.clone(), Style::default().add_modifier(Modifier::BOLD)),
          Span::from(p.4.clone()),
        ])];
        ListItem::new(lines)
      })
      .collect();

    // Create a List from all list items and highlight the currently selected one
    let items = List::new(items)
      .block(Block::default().borders(Borders::NONE).title(""))
      .style(self.config.uda_style_report_completion_pane)
      .highlight_style(self.config.uda_style_report_completion_pane_highlight)
      .highlight_symbol(self.config.uda_selection_indicator.as_str());

    let area = f.area();

    let mut rect = rect;
    rect.height = std::cmp::min(area.height / 2, self.completion_list.len() as u16 + 2);
    rect.width = std::cmp::min(
      area.width / 2,
      self.completion_list.max_width().unwrap_or(40).try_into().unwrap_or(area.width / 2),
    );
    rect.y = rect.y.saturating_sub(rect.height);
    if cursor_position as u16 + rect.width >= area.width {
      rect.x = area.width - rect.width;
    } else {
      rect.x = cursor_position as u16;
    }

    // We can now render the item list
    f.render_widget(Clear, rect);
    f.render_stateful_widget(items, rect, &mut self.completion_list.state);
  }

  fn draw_command(
    &self,
    f: &mut Frame,
    rect: Rect,
    text: &str,
    title: (Span, Option<Span>),
    position: usize,
    cursor: bool,
    error: Option<String>,
    ghost_text: Option<&str>,
  ) {
    let rendered_text = utils::display_control_chars(text);
    let rendered_ghost_text = ghost_text.map(utils::display_control_chars);

    // f.render_widget(Clear, rect);
    if cursor {
      let position = Position::new(std::cmp::min(rect.x + position as u16, rect.x + rect.width.saturating_sub(2)), rect.y + 1);
      f.set_cursor_position(position);
    }
    let rects = Layout::default()
      .direction(Direction::Vertical)
      .constraints([Constraint::Length(1), Constraint::Min(0)].as_ref())
      .split(rect);

    // render command title
    let mut style = self.config.uda_style_command;
    if error.is_some() {
      style = self.config.uda_style_command_error;
    };
    let title_spans = if let Some(subtitle) = title.1 {
      Line::from(vec![title.0, Span::from(" ["), subtitle, Span::from("]")])
    } else {
      Line::from(vec![title.0])
    };
    let title = Paragraph::new(Text::from(title_spans)).style(style);
    f.render_widget(title, rects[0]);

    // render command with optional ghost text suffix
    let scroll = (0, ((position + 2) as u16).saturating_sub(rects[1].width));
    let p = if let Some(ghost) = rendered_ghost_text {
      let line = Line::from(vec![Span::raw(rendered_text), Span::styled(ghost, Style::default().fg(Color::DarkGray))]);
      Paragraph::new(Text::from(line)).scroll(scroll)
    } else {
      Paragraph::new(Text::from(rendered_text)).scroll(scroll)
    };
    f.render_widget(p, rects[1]);
  }

  fn draw_task_details(&mut self, f: &mut Frame, rect: Rect) {
    if self.tasks.get(self.current_selection).is_none() {
      let p = Paragraph::new(Text::from("Task not found")).block(Block::default().borders(Borders::TOP));
      f.render_widget(p, rect);
      return;
    }
    let selected = self.current_selection;
    let task_id = self.tasks[selected].id().unwrap_or_default();
    let task_uuid = *self.tasks[selected].uuid();

    let data = match self.task_details.get(&task_uuid) {
      Some(s) => s.clone(),
      None => "Loading task details ...".to_string(),
    };
    self.task_details_scroll = std::cmp::min(
      (data.lines().count() as u16).saturating_sub(rect.height).saturating_add(2),
      self.task_details_scroll,
    );
    let p = Paragraph::new(Text::from(&data[..]))
      .block(Block::default().borders(Borders::TOP))
      .scroll((self.task_details_scroll, 0));
    f.render_widget(p, rect);
  }

  fn task_details_scroll_up(&mut self) {
    self.task_details_scroll = self.task_details_scroll.saturating_sub(1);
  }

  fn task_details_scroll_down(&mut self) {
    self.task_details_scroll = self.task_details_scroll.saturating_add(1);
  }

  fn task_by_index(&self, i: usize) -> Option<Task> {
    let tasks = &self.tasks;
    if i >= tasks.len() { None } else { Some(tasks[i].clone()) }
  }

  fn task_by_uuid(&self, uuid: Uuid) -> Option<Task> {
    let tasks = &self.tasks;
    let m = tasks.iter().find(|t| *t.uuid() == uuid);
    m.cloned()
  }

  fn task_by_id(&self, id: u64) -> Option<Task> {
    let tasks = &self.tasks;
    let m = tasks.iter().find(|t| t.id() == Some(id));
    m.cloned()
  }

  fn task_index_by_id(&self, id: u64) -> Option<usize> {
    let tasks = &self.tasks;
    tasks.iter().position(|t| t.id() == Some(id))
  }

  fn task_index_by_uuid(&self, uuid: Uuid) -> Option<usize> {
    let tasks = &self.tasks;
    tasks.iter().position(|t| *t.uuid() == uuid)
  }

  fn style_for_task(&self, task: &Task) -> Style {
    let virtual_tag_names_in_precedence = &self.config.rule_precedence_color;

    let mut style = Style::default();

    for tag_name in virtual_tag_names_in_precedence.iter().rev() {
      if tag_name == "uda.priority." || tag_name == "priority" {
        if let Some(p) = task.priority() {
          let s = self.config.color.get(&format!("color.uda.priority.{}", p)).copied().unwrap_or_default();
          style = style.patch(s);
        }
      } else if tag_name == "uda." {
        for (uda_name, uda_value) in task.uda().iter() {
          let uda_value_str = match uda_value {
            UDAValue::Str(s) => s.to_string(),
            UDAValue::F64(f) => f.to_string(),
            UDAValue::U64(u) => u.to_string(),
          };
          let color_uda_name = format!("color.uda.{}.{}", uda_name, uda_value_str);
          let s = self.config.color.get(&color_uda_name).copied().unwrap_or_default();
          style = style.patch(s);
        }
      } else if tag_name == "tag." {
        if let Some(tags) = task.tags() {
          for t in tags {
            let color_tag_name = format!("color.tag.{}", t);
            let s = self.config.color.get(&color_tag_name).copied().unwrap_or_default();
            style = style.patch(s);
          }
        }
      } else if tag_name == "project." {
        if let Some(p) = task.project() {
          let s = self.config.color.get(&format!("color.project.{}", p)).copied().unwrap_or_default();
          style = style.patch(s);
        }
      } else if tag_name == "keyword." {
        let desc = task.description();
        for (keyword, kw_style) in &self.config.color_keywords {
          if desc.contains(keyword.as_str()) {
            style = style.patch(*kw_style);
          }
        }
      } else if task
        .tags()
        .unwrap_or(&vec![])
        .contains(&tag_name.to_string().replace('.', "").to_uppercase())
      {
        let color_tag_name = format!("color.{}", tag_name);
        let s = self.config.color.get(&color_tag_name).copied().unwrap_or_default();
        style = style.patch(s);
      }
    }

    style
  }

  fn task_report_row_style(&self, row_index: usize, task: &Task) -> Style {
    let base_style = if row_index % 2 == 1 && self.config.uda_task_report_use_alternate_style {
      self.config.color.get("color.alternate").copied().unwrap_or_default()
    } else {
      Style::default()
    };

    if self.report == "myprojects" && is_overview(task) {
      return base_style.add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    }
    if self.report == "myprojects" && has_tag(task, "view") {
      return base_style;
    }
    let style = base_style.patch(self.style_for_task(task));
    if crate::handoff_board::is_handoffs(&self.report) && has_tag(task, "settled") {
      style.add_modifier(Modifier::DIM)
    } else {
      style
    }
  }

  pub fn calculate_widths(config: &Config, tasks: &[Vec<String>], headers: &[String], columns: &[String], maximum_column_width: u16) -> Vec<usize> {
    // naive implementation of calculate widths
    let mut widths = headers.iter().map(String::len).collect::<Vec<usize>>();

    for row in tasks.iter() {
      for (i, cell) in row.iter().enumerate() {
        widths[i] = std::cmp::max(cell.len(), widths[i]);
      }
    }

    for (i, header) in headers.iter().enumerate() {
      if is_description_column(header, columns.get(i)) {
        // always give description or definition the most room to breath
        widths[i] = maximum_column_width as usize;
        break;
      }
    }
    // capped columns stop growing, so trimming leaves the room to the description
    for (i, column) in columns.iter().enumerate() {
      let attribute = column.split('.').next().unwrap_or(column);
      if let Some(max) = config.uda_task_report_column_max_width.get(attribute).filter(|_| {
        !((attribute == "linear_issue_id" && headers.iter().any(|h| h == "Lin"))
          || (attribute == "linear_status" && headers.iter().any(|h| h == "Status")))
      }) {
        widths[i] = std::cmp::min(widths[i], *max);
      }
    }
    if let Some(first) = widths.first_mut() {
      if columns.first().is_some_and(String::is_empty) {
        // A dedicated gutter gets the width of the widest marker. The
        // column spacing supplies its trailing space in every selection mode.
        *first = [
          &config.uda_selection_indicator,
          &config.uda_mark_indicator,
          &config.uda_unmark_indicator,
          &config.uda_mark_highlight_indicator,
          &config.uda_unmark_highlight_indicator,
        ]
        .into_iter()
        .map(|marker| marker.trim_end().width())
        .max()
        .unwrap_or_default();
      } else {
        *first += config.uda_selection_indicator.width();
      }
    }

    // now start trimming
    let trim_target = maximum_column_width.saturating_sub(headers.len() as u16) as usize;
    while widths.iter().sum::<usize>() >= trim_target {
      let index = widths
        .iter()
        .enumerate()
        .filter(|(i, width)| !matches!(headers[*i].as_str(), "Lin" | "Status") && **width > 1)
        .max_by_key(|(_, width)| *width)
        .map(|(i, _)| i)
        .unwrap_or_else(|| widths.iter().position(|i| i == widths.iter().max().unwrap_or(&0)).unwrap_or_default());
      if widths[index] == 1 {
        break;
      }
      widths[index] -= 1;
    }

    widths
  }

  fn draw_task_report(&mut self, f: &mut Frame, rect: Rect) {
    let (tasks, headers, columns) = self.get_task_report();

    if tasks.is_empty() || (crate::handoff_board::is_handoffs(&self.report) && usize::from(rect.width) <= headers.len() + 2) {
      self.handoff_selected_row_y = None;
      self.selection_publisher.publish(None);
      f.render_widget(Block::default(), rect);
      return;
    }

    let body = Rect::new(rect.x, rect.y.saturating_add(1), rect.width, rect.height.saturating_sub(1));
    let needs_scrollbar = tasks.len() > usize::from(body.height);
    let table_rect = Rect {
      width: rect.width.saturating_sub(u16::from(needs_scrollbar)),
      ..rect
    };
    let maximum_column_width = table_rect.width;
    let widths = Self::calculate_widths(&self.config, &tasks, &headers, &columns, maximum_column_width);

    for (i, header) in headers.iter().enumerate() {
      if is_description_column(header, columns.get(i)) {
        self.task_report_table.description_width = widths[i].saturating_sub(1);
        break;
      }
    }
    let selected = self.current_selection;
    let header = headers.iter();
    let mut expanded: Vec<(Option<usize>, Vec<String>)> = Vec::new();
    for (i, row) in tasks.iter().enumerate() {
      expanded.push((Some(i), row.clone()));
    }
    let mut rows = vec![];
    let mut highlight_style = Style::default();
    let mut pos = 0;
    for (physical, (index, task)) in expanded.iter().enumerate() {
      let style = index
        .and_then(|i| self.tasks.get(i).map(|task| self.task_report_row_style(i, task)))
        .unwrap_or_else(|| Style::default().add_modifier(Modifier::BOLD));
      if *index == Some(selected) {
        pos = physical;
        highlight_style = style.patch(self.config.uda_style_report_selection);
        if self.config.uda_selection_bold {
          highlight_style = highlight_style.add_modifier(Modifier::BOLD);
        }
        if self.config.uda_selection_italic {
          highlight_style = highlight_style.add_modifier(Modifier::ITALIC);
        }
        if self.config.uda_selection_dim {
          highlight_style = highlight_style.add_modifier(Modifier::DIM);
        }
        if self.config.uda_selection_blink {
          highlight_style = highlight_style.add_modifier(Modifier::SLOW_BLINK);
        }
        if self.config.uda_selection_reverse {
          highlight_style = highlight_style.add_modifier(Modifier::REVERSED);
        }
      }
      rows.push(Row::StyledData(task.iter(), style));
    }

    let constraints: Vec<Constraint> = widths
      .iter()
      .map(|i| Constraint::Length((*i).try_into().unwrap_or(maximum_column_width)))
      .collect();

    let t = Table::new(header, rows.into_iter())
      .header_gap(0)
      .header_style(
        self
          .config
          .color
          .get("color.label")
          .copied()
          .unwrap_or_default()
          .add_modifier(Modifier::UNDERLINED),
      )
      .highlight_style(highlight_style)
      .highlight_symbol(&self.config.uda_selection_indicator)
      .mark_highlight_symbol(&self.config.uda_mark_highlight_indicator)
      .unmark_highlight_symbol(&self.config.uda_unmark_highlight_indicator)
      .mark_symbol(&self.config.uda_mark_indicator)
      .unmark_symbol(&self.config.uda_unmark_indicator)
      .widths(&constraints)
      .muted_status_column(if self.report == "myprojects" {
        headers.iter().position(|h| h == "Status")
      } else {
        None
      });

    if crate::handoff_board::is_handoffs(&self.report) {
      let mut physical_state = TaskwarriorTuiTableState::default();
      physical_state.select(Some(pos));
      if matches!(self.task_table_state.mode(), TableMode::MultipleSelection) {
        physical_state.multiple_selection();
      }
      for marked in self.task_table_state.marked() {
        if let Some(p) = expanded.iter().position(|(index, _)| *index == Some(*marked)) {
          physical_state.mark(Some(p));
        }
      }
      f.render_stateful_widget(t, table_rect, &mut physical_state);
      self.handoff_selected_row_y = selected_row_screen_y(rect.y, 1, physical_state.offset(), pos).map(|y| (selected, y));
    } else {
      f.render_stateful_widget(t, table_rect, &mut self.task_table_state);
      self.handoff_selected_row_y = self
        .task_table_state
        .current_selection()
        .and_then(|selected| selected_row_screen_y(rect.y, 1, self.task_table_state.offset(), selected).map(|y| (selected, y)));
    }
    // Publish after rendering: only now is the selected row's screen line known.
    let row = self
      .handoff_selected_row_y
      .and_then(|(selected, y)| (selected == self.current_selection).then_some(y));
    let selection = self.tasks.get(self.current_selection).map(|task| (*task.uuid(), row));
    self.selection_publisher.publish(selection);
    if needs_scrollbar {
      let mut widget = Scrollbar::new(pos, expanded.len());
      widget.pos_style = self.config.uda_style_report_scrollbar;
      widget.pos_symbol.clone_from(&self.config.uda_scrollbar_indicator);
      widget.area_style = self.config.uda_style_report_scrollbar_area;
      widget.area_symbol.clone_from(&self.config.uda_scrollbar_area);
      f.render_widget(widget, body);
    }
  }

  fn get_task_report(&mut self) -> (Vec<Vec<String>>, Vec<String>, Vec<String>) {
    if crate::handoff_board::is_handoffs(&self.report) {
      let mut fields = vec![("", ""), ("priority", "Pri")];
      let area_column = fields.len();
      fields.extend([("area", "Area"), ("kind", "Kind"), ("issue", "Issue"), ("description", "Desc")]);
      let (columns, labels): (Vec<String>, Vec<String>) = fields.into_iter().map(|(column, label)| (column.into(), label.into())).unzip();
      let rows = self
        .tasks
        .iter()
        .map(|task| {
          let mut row: Vec<String> = columns
            .iter()
            .map(|column| match column.as_str() {
              "" => String::new(),
              "priority" => match task.priority().map(String::as_str) {
                Some(priority @ ("H" | "M" | "L")) => priority.into(),
                _ => String::new(),
              },
              _ => self.task_report_table.get_string_attribute(column, task, &self.tasks),
            })
            .collect();
          if row[area_column].is_empty() {
            row[area_column] = "other".into();
          }
          if has_tag(task, "settled") {
            let desc = columns.iter().position(|c| c == "description").unwrap();
            row[desc] = format!("obsolete: press d | {}", row[desc]);
          }
          row
        })
        .collect();
      return (rows, labels, columns);
    }

    if self.report == "myprojects" {
      let context = if self.project_input.is_empty() {
        &self.tasks
      } else {
        &self.project_input
      };
      let presentation = crate::project_tree::presentation(&self.tasks, context);
      let labels = vec!["ID", "Project", "Type", "State", "Action", "Description", "Lin", "Status", "Due"];
      let columns = vec![
        "id",
        "project",
        "view_kind",
        "view_state",
        "view_action",
        "description",
        "linear_issue_id",
        "linear_status",
        "due.relative",
      ];
      let mut rows: Vec<Vec<String>> = self
        .tasks
        .iter()
        .zip(presentation)
        .map(|(task, row)| {
          vec![
            task.id().map(|id| id.to_string()).unwrap_or_default(),
            row.project,
            row.kind,
            if self.project_jumped.contains(task.uuid()) {
              format!("↑ {}", row.state)
            } else {
              row.state
            },
            row.action,
            utils::display_control_chars(&row.description),
            row.linear,
            row.linear_status,
            self.task_report_table.get_string_attribute("due.relative", task, &self.tasks),
          ]
        })
        .collect();
      if self.project_unsorted_count > 0 {
        let mut row = vec![String::new(); labels.len()];
        row[1] = format!("Unsorted ({})", self.project_unsorted_count);
        rows.push(row);
      }
      return (
        rows,
        labels.into_iter().map(str::to_string).collect(),
        columns.into_iter().map(str::to_string).collect(),
      );
    }
    self.task_report_table.generate_table(&self.tasks);
    self.task_report_table.simplify_table()
  }

  pub async fn update(&mut self, force: bool) -> Result<()> {
    trace!("self.update({:?});", force);
    // While a queued export is outstanding its result will reflect the change
    // a tick would notice, so only an explicit refresh queues another.
    let changed = self.export_in_flight.is_none() && self.tasks_changed_since(self.last_export).unwrap_or(true);
    if force || self.dirty || changed {
      self.get_context()?;
      // With the worker the export lands later, so the row to follow is
      // picked when it lands, not now.
      if self.worker.is_none() {
        if (self.selection_follow || self.report == "myprojects") && self.current_selection_uuid.is_none() && self.current_selection_id.is_none() {
          self.current_selection_uuid = self.task_current().map(|task| *task.uuid());
        }
        self.selection_follow = true;
      }

      self.task_report_table.export_headers(None, &self.report, &self.task_exe)?;
      if self.worker.is_some() {
        self.request_export();
      } else {
        self.export_tasks()?;
      }
      if self.config.uda_task_report_use_all_tasks_for_completion {
        self.export_all_tasks()?;
      }
      self.contexts.update_data(&self.task_exe)?;
      self.reports.update_data(&self.report, &Self::task_show_output(&self.task_exe)?);
      self.projects_dirty = true;
      self.timesheet_dirty = true;
      self.update_tags();
      self.task_details.clear();
      self.task_details_modified.clear();
      self.dirty = false;
      self.save_history()?;

      // Some operations like export or summary change the taskwarrior database.
      // The export time therefore gets set at the end, to avoid an infinite update loop.
      self.last_export = Some(std::time::SystemTime::now());
    }
    if self.mode == Mode::Projects && self.projects_dirty {
      self.projects.update_data(&self.task_exe)?;
      self.projects_dirty = false;
    }
    if self.mode == Mode::Timesheet && self.timesheet_dirty {
      self.update_timesheet()?;
      self.timesheet_dirty = false;
    }
    self.cursor_fix();
    self.selection_fix();
    self.update_task_table_state();
    if self.task_report_info_show {
      self.update_task_details().await?;
    }

    Ok(())
  }

  pub fn selection_fix(&mut self) {
    if let Some(id) = self.current_selection_id
      && let Some(i) = self.task_index_by_id(id)
    {
      self.current_selection = i;
      self.current_selection_id = None;
    }

    if let Some(uuid) = self.current_selection_uuid
      && let Some(i) = self.task_index_by_uuid(uuid)
    {
      self.current_selection = i;
      self.current_selection_uuid = None;
    }
  }

  pub fn save_history(&mut self) -> Result<()> {
    self.filter_history.write()?;
    self.command_history.write()?;
    Ok(())
  }

  pub fn cursor_fix(&mut self) {
    // Clamping through the navigation handler would clear the saved UUID
    // before selection_fix can find it after rows disappear or regroup.
    self.current_selection = self.current_selection.min(self.project_row_count().saturating_sub(1));
  }

  pub async fn update_task_details(&mut self) -> Result<()> {
    if self.tasks.is_empty() {
      return Ok(());
    }

    let defaultwidth = self.terminal_width.saturating_sub(2);
    if self.task_details_defaultwidth != defaultwidth {
      self.task_details.clear();
      self.task_details_modified.clear();
      self.task_details_defaultwidth = defaultwidth;
    }

    // remove task_details of tasks not in task report
    let mut to_delete = vec![];
    for k in self.task_details.keys() {
      if !self.tasks.iter().map(Task::uuid).any(|x| x == k) {
        to_delete.push(*k);
      }
    }
    for k in to_delete {
      self.task_details.remove(&k);
      self.task_details_modified.remove(&k);
    }

    let selected = self.current_selection;
    if selected >= self.tasks.len() {
      return Ok(());
    }

    let mut l = vec![selected];

    for s in 1..=self.config.uda_task_detail_prefetch {
      l.insert(0, std::cmp::min(selected.saturating_sub(s), self.tasks.len() - 1));
      l.push(std::cmp::min(selected + s, self.tasks.len() - 1));
    }

    l.dedup();

    let (tx, mut rx) = tokio::sync::mpsc::channel(100);
    let tasks = self.tasks.clone();
    let task_exe = self.task_exe.clone();
    for s in &l {
      if tasks.is_empty() {
        return Ok(());
      }
      if s >= &tasks.len() {
        break;
      }
      let task_uuid = *tasks[*s].uuid();
      let task_modified = tasks[*s].modified().cloned();
      let cached_modified = self.task_details_modified.get(&task_uuid).cloned();
      if !self.task_details.contains_key(&task_uuid) || cached_modified != Some(task_modified.clone()) {
        debug!("Running task details for {}", task_uuid);
        let _tx = tx.clone();
        let task_exe = task_exe.clone();
        tokio::spawn(async move {
          let output = tokio::process::Command::new(&task_exe)
            .arg("rc.color=off")
            .arg("rc._forcecolor=off")
            .arg(format!("rc.defaultwidth={}", defaultwidth))
            .arg(format!("{}", task_uuid))
            .output()
            .await;
          if let Ok(output) = output {
            let data = String::from_utf8_lossy(&output.stdout).to_string();
            _tx.send(Some((task_uuid, task_modified, data))).await.unwrap();
          }
        });
      }
    }
    drop(tx);
    while let Some(Some((task_uuid, task_modified, data))) = rx.recv().await {
      self.task_details.insert(task_uuid, data);
      self.task_details_modified.insert(task_uuid, task_modified);
    }
    Ok(())
  }

  pub fn update_task_table_state(&mut self) {
    trace!("self.update_task_table_state()");
    self.task_table_state.select(Some(self.current_selection));

    for uuid in self.marked.clone() {
      if self.task_by_uuid(uuid).is_none() {
        self.marked.remove(&uuid);
      }
    }

    if self.marked.is_empty() {
      self.task_table_state.single_selection();
    }

    self.task_table_state.clear();

    for uuid in &self.marked {
      self.task_table_state.mark(self.task_index_by_uuid(*uuid));
    }
  }

  pub fn context_next(&mut self) {
    let n = self.contexts.filtered_indices().len();
    if n == 0 {
      return;
    }
    let i = match self.contexts.table_state.current_selection() {
      Some(i) => {
        if i >= n - 1 {
          0
        } else {
          i + 1
        }
      }
      None => 0,
    };
    self.contexts.table_state.select(Some(i));
  }

  pub fn context_previous(&mut self) {
    let n = self.contexts.filtered_indices().len();
    if n == 0 {
      return;
    }
    let i = match self.contexts.table_state.current_selection() {
      Some(i) => {
        if i == 0 {
          n - 1
        } else {
          i - 1
        }
      }
      None => 0,
    };
    self.contexts.table_state.select(Some(i));
  }

  pub fn context_select(&mut self) -> Result<bool> {
    let fi = self.contexts.table_state.current_selection().unwrap_or_default();
    let indices = self.contexts.filtered_indices();
    let Some(ri) = indices.get(fi).copied() else {
      return Ok(false);
    };
    let context = self.contexts.rows.get(ri).map(|r| r.name.clone()).unwrap_or_default();
    if context.is_empty() {
      return Ok(false);
    }
    let mut command = std::process::Command::new(&self.task_exe);
    command.arg("context").arg(context);
    command.output()?;
    Ok(true)
  }

  fn context_selected_row_index(&self) -> Option<usize> {
    let fi = self.contexts.table_state.current_selection()?;
    self.contexts.filtered_indices().get(fi).copied()
  }

  fn restore_context_selection(&mut self, previous_row_index: Option<usize>) {
    let indices = self.contexts.filtered_indices();
    let selection = previous_row_index
      .and_then(|ri| indices.iter().position(|&filtered_ri| filtered_ri == ri))
      .or_else(|| (!indices.is_empty()).then_some(0));
    self.contexts.table_state.select(selection);
  }

  async fn maybe_autoselect_context_menu(&mut self) -> Result<()> {
    if !self.config.uda_context_menu_select_on_move {
      return Ok(());
    }

    if self.error.is_some() {
      self.previous_mode = Some(self.mode.clone());
      self.mode = Mode::Tasks(Action::Error);
      return Ok(());
    }

    match self.context_select() {
      Ok(true) => self.update(true).await?,
      Ok(false) => {}
      Err(e) => {
        self.error = Some(e.to_string());
      }
    }

    Ok(())
  }

  pub fn report_next(&mut self) {
    let n = self.reports.filtered_indices().len();
    if n == 0 {
      return;
    }
    let i = match self.reports.table_state.current_selection() {
      Some(i) => {
        if i >= n - 1 {
          0
        } else {
          i + 1
        }
      }
      None => 0,
    };
    self.reports.table_state.select(Some(i));
  }

  pub fn report_previous(&mut self) {
    let n = self.reports.filtered_indices().len();
    if n == 0 {
      return;
    }
    let i = match self.reports.table_state.current_selection() {
      Some(i) => {
        if i == 0 {
          n - 1
        } else {
          i - 1
        }
      }
      None => 0,
    };
    self.reports.table_state.select(Some(i));
  }

  pub fn report_select(&mut self, data: &str) -> Result<bool> {
    let fi = self.reports.table_state.current_selection().unwrap_or_default();
    let indices = self.reports.filtered_indices();
    let Some(ri) = indices.get(fi).copied() else {
      return Ok(false);
    };
    let report = self.reports.rows.get(ri).map(|r| r.name.clone()).unwrap_or_default();
    if report.is_empty() {
      return Ok(false);
    }

    self.select_report(&report, data)?;
    Ok(true)
  }

  fn report_view(&self) -> ReportView {
    ReportView {
      report: self.report.clone(),
      filter: self.filter.as_str().to_string(),
      selection: self.task_current().map(|task| *task.uuid()).or(self.current_selection_uuid),
      marked: self.tab_marks_pending.as_ref().unwrap_or(&self.marked).clone(),
      show_info: self.task_report_info_show,
      project_filter_before: self.project_filter_before.clone(),
    }
  }

  async fn open_report_tab(&mut self, tab: ReportTab) -> Result<()> {
    if tab == ReportTab::from_report(&self.report) {
      self.mode = Mode::Tasks(Action::Report);
      return self.update(false).await;
    }
    let saved = match tab {
      ReportTab::Tasks => self.tasks_tab.clone(),
      ReportTab::Projects => self.projects_tab.clone(),
      ReportTab::Triage => self.triage_tab.clone(),
    };
    let report = saved.as_ref().map(|view| view.report.as_str()).unwrap_or(tab.default_report());
    let data = Self::with_project_defaults(&Self::task_show_output(&self.task_exe)?);
    self.select_report(report, &data)?;
    self.mode = Mode::Tasks(Action::Report);
    if let Some(view) = saved {
      self.filter.update(&view.filter, view.filter.len(), &mut self.changes);
      self.current_selection_uuid = view.selection;
      self.tab_marks_pending = Some(view.marked);
      self.task_report_info_show = view.show_info;
      self.project_filter_before = view.project_filter_before;
    } else if tab == ReportTab::Projects {
      self.task_report_info_show = false;
    }
    self.update(true).await
  }

  // Keep the footer in the existing command area and drop whole optional
  // labels from the end when the terminal is narrow.
  fn shortcut_legend(&self, width: u16) -> String {
    let key = |code: KeyCode| match code {
      KeyCode::Char(c) => c.to_string(),
      KeyCode::Ctrl(c) => format!("^{}", c.to_ascii_uppercase()),
      other => format!("{other:?}"),
    };
    let mut items: Vec<(String, bool)> = match self.mode {
      Mode::Tasks(_) | Mode::Projects => {
        let projects = self.report == "myprojects";
        let sync = match &self.sync_status {
          Some((_, issue, None)) => format!("{} sync [Syncing {issue}…]", key(self.keyconfig.sync_issue)),
          Some((_, issue, Some(_))) => format!("{} sync [Synced {issue}]", key(self.keyconfig.sync_issue)),
          None if self.keyconfig.sync_issue == KeyCode::Char('S') && self.task_current().is_some_and(|task| has_tag(&task, "piotr")) => {
            "S handoff".into()
          }
          None => format!("{} sync", key(self.keyconfig.sync_issue)),
        };
        let triage = self.report == "triage";
        let mut items = vec![(
          if projects {
            format!("R report: {}", self.project_report)
          } else {
            format!("{} report: {}", key(self.keyconfig.report_menu), self.report)
          },
          self.sync_status.is_none(),
        )];
        if triage {
          items.push((sync, self.sync_status.is_some()));
          items.extend([
            (format!("{} accept", key(self.keyconfig.shortcut3)), true),
            (format!("{} decline", key(self.keyconfig.shortcut5)), true),
            (format!("{} assign", key(self.keyconfig.shortcut7)), true),
            (format!("{} details", key(self.keyconfig.zoom)), true),
          ]);
        } else {
          items.extend([
            (format!("{} act", key(self.keyconfig.start_stop)), self.sync_status.is_none()),
            ("b brief".to_string(), false),
            (sync, self.sync_status.is_some()),
            (format!("{} {}", key(self.keyconfig.done), if projects { "ack" } else { "done" }), false),
          ]);
        }
        if projects {
          items.extend([("^O zoom".to_string(), false), ("O collapse".to_string(), false)]);
        }
        items.push((format!("{} filter", key(self.keyconfig.filter)), false));
        let handoff =
          crate::handoff_board::is_handoffs(&self.report) || (projects && self.task_current().is_some_and(|task| has_tag(&task, "piotr")));
        let legend = if handoff {
          self.config.legend("handoffs")
        } else if projects {
          self.config.legend("default")
        } else {
          self.config.legend(&self.report)
        };
        items.extend([
          (
            format!("{}/{} views", key(self.keyconfig.previous_tab), key(self.keyconfig.next_tab)),
            false,
          ),
          (format!("{} help", key(self.keyconfig.help)), false),
        ]);
        for item in legend
          .split("  ")
          .flat_map(|item| item.split('|'))
          .map(str::trim)
          .filter(|item| !item.is_empty())
        {
          let Some(token) = item.split_whitespace().next() else { continue };
          if projects && !token.starts_with(|c: char| c.is_ascii_digit()) {
            continue;
          }
          // Keys that do nothing in Triage stay out of its footer.
          if triage && (token == "b" || (numbered(token) && !TRIAGE_LEGEND_KEYS.contains(&token))) {
            continue;
          }
          let used = items
            .iter()
            .filter_map(|(label, _)| label.split_whitespace().next())
            .any(|existing| existing == token || existing.split('/').any(|part| part == token));
          if !used {
            items.push((item.to_string(), false));
          }
        }
        items
      }
      Mode::Timesheet => vec![
        (format!("{}/{} scroll", key(self.keyconfig.up), key(self.keyconfig.down)), true),
        (format!("{}/{} page", key(self.keyconfig.page_up), key(self.keyconfig.page_down)), false),
        (
          format!("{}/{} views", key(self.keyconfig.previous_tab), key(self.keyconfig.next_tab)),
          false,
        ),
        (format!("{} quit", key(self.keyconfig.quit)), false),
      ],
      Mode::Calendar => {
        let mut items = vec![(format!("{}/{} year", key(self.keyconfig.up), key(self.keyconfig.down)), true)];
        if self.config.uda_change_focus_rotate {
          items.push((
            format!("{}/{} views", key(self.keyconfig.previous_tab), key(self.keyconfig.next_tab)),
            false,
          ));
        } else {
          items.push((format!("{} previous view", key(self.keyconfig.previous_tab)), false));
        }
        items.push((format!("{} quit", key(self.keyconfig.quit)), false));
        items
      }
    };
    // Numbered shortcuts sit together in key order, where the first one was.
    let token = |label: &str| label.split_whitespace().next().unwrap_or_default().to_string();
    if let Some(start) = items.iter().position(|(label, _)| numbered(&token(label))) {
      let (mut keys, rest): (Vec<_>, Vec<_>) = items.into_iter().partition(|(label, _)| numbered(&token(label)));
      keys.sort_by_key(|(label, _)| token(label));
      items = rest;
      items.splice(start..start, keys);
    }
    let width = usize::from(width);
    while items.iter().map(|(item, _)| item.width()).sum::<usize>() + 2 * items.len().saturating_sub(1) > width {
      if let Some(index) = items.iter().rposition(|(_, required)| !required) {
        items.remove(index);
      } else {
        items.pop();
      }
      if items.is_empty() {
        break;
      }
    }
    items.into_iter().map(|(item, _)| item).collect::<Vec<_>>().join("  ")
  }

  fn shortcut_legend_line(&self, width: u16) -> Line<'static> {
    let legend = self.shortcut_legend(width);
    if let Some((_, issue, Some(_))) = &self.sync_status {
      let confirmation = format!("[Synced {issue}]");
      if let Some((before, after)) = legend.split_once(&confirmation) {
        return Line::from(vec![
          Span::raw(before.to_string()),
          Span::styled(confirmation, Style::default().add_modifier(Modifier::SLOW_BLINK)),
          Span::raw(after.to_string()),
        ]);
      }
    }
    Line::raw(legend)
  }

  fn draw_shortcut_footer(&self, f: &mut Frame, rect: Rect) {
    f.render_widget(
      Paragraph::new(self.shortcut_legend_line(rect.width)).style(self.config.uda_style_command),
      rect,
    );
  }

  fn project_control(&mut self, key: KeyCode) -> bool {
    if self.report != "myprojects" {
      return false;
    }
    let selected = self.task_current().map(|task| *task.uuid()).or(self.current_selection_uuid);
    let selected_group = self
      .task_current()
      .map(|task| crate::project_tree::project_group(&task, &self.project_input));
    let on_unsorted = self.project_unsorted_count > 0 && self.current_selection == self.tasks.len();
    let mut select_unsorted = false;
    let selected = match key {
      KeyCode::Ctrl('o') | KeyCode::Esc if self.project_zoom.is_some() => {
        let (_, uuid) = self.project_zoom.take().unwrap();
        select_unsorted = uuid.is_none();
        uuid
      }
      KeyCode::Ctrl('o') => {
        if on_unsorted {
          self.project_zoom = Some((crate::project_tree::ProjectGroup::Unsorted, None));
        } else if let Some(task) = self.task_current() {
          self.project_zoom = Some((crate::project_tree::project_group(&task, &self.project_input), Some(*task.uuid())));
        }
        selected
      }
      KeyCode::Char('O') => {
        self.project_collapsed = !self.project_collapsed;
        if self.project_collapsed && self.project_zoom.is_none() {
          match selected_group {
            Some(crate::project_tree::ProjectGroup::Unsorted) => select_unsorted = true,
            Some(group) => {
              return self.collapse_to_group(group);
            }
            None => {}
          }
        } else if on_unsorted {
          select_unsorted = true;
        }
        selected
      }
      KeyCode::Char('R') => {
        let reports = &self.config.uda_project_reports;
        let next = reports
          .iter()
          .position(|report| report.name == self.project_report)
          .map_or(0, |index| (index + 1) % reports.len().max(1));
        if self.apply_project_report(next) && self.project_collapsed && self.project_zoom.is_none() {
          match selected_group {
            Some(crate::project_tree::ProjectGroup::Unsorted) => select_unsorted = true,
            Some(group) => {
              self.arrange_project_rows();
              return self.collapse_to_group(group);
            }
            None => {}
          }
        }
        selected
      }
      _ => return false,
    };
    self.arrange_projects();
    if select_unsorted {
      self.current_selection = if self.project_unsorted_count > 0 {
        self.tasks.len()
      } else {
        self
          .tasks
          .iter()
          .position(|task| crate::project_tree::project_group(task, &self.project_input) == crate::project_tree::ProjectGroup::Unsorted)
          .unwrap_or(0)
      };
    }
    self.marked.retain(|uuid| self.tasks.iter().any(|task| task.uuid() == uuid));
    self.current_selection_uuid = if select_unsorted { None } else { selected };
    self.current_selection_id = None;
    self.selection_fix();
    self.cursor_fix();
    self.update_task_table_state();
    true
  }

  // Switch to the report at `index` of the configured cycle. Returns whether one
  // exists; an empty configuration keeps the built-in defaults. A report can
  // start collapsed; otherwise the O state carries over.
  fn apply_project_report(&mut self, index: usize) -> bool {
    let Some(report) = self.config.uda_project_reports.get(index).cloned() else {
      self.project_report = "next".into();
      self.project_options = crate::project_tree::ViewOptions::default();
      return false;
    };
    self.project_report = report.name;
    self.project_options = report.options;
    self.project_collapsed |= report.collapsed;
    true
  }

  fn arrange_projects(&mut self) {
    self.arrange_project_rows();
    self.apply_project_zoom();
  }

  fn arrange_project_rows(&mut self) {
    self.tasks = crate::project_tree::arrange(
      self
        .project_input
        .iter()
        .filter(|task| !self.hidden_tasks.contains_key(task.uuid()))
        .cloned()
        .collect(),
      &self.project_options,
    );
  }

  fn project_row_count(&self) -> usize {
    self.tasks.len() + usize::from(self.report == "myprojects" && self.project_unsorted_count > 0)
  }

  fn collapse_to_group(&mut self, group: crate::project_tree::ProjectGroup) -> bool {
    self.apply_project_zoom();
    self.marked.retain(|uuid| self.tasks.iter().any(|task| task.uuid() == uuid));
    self.current_selection = self
      .tasks
      .iter()
      .position(|task| crate::project_tree::project_group(task, &self.project_input) == group)
      .unwrap_or(0);
    self.current_selection_uuid = None;
    self.current_selection_id = None;
    self.update_task_table_state();
    true
  }

  fn apply_project_zoom(&mut self) {
    self.project_unsorted_count = 0;
    if let Some((group, _)) = &self.project_zoom {
      self
        .tasks
        .retain(|task| crate::project_tree::project_group(task, &self.project_input) == *group);
    } else if self.project_collapsed {
      self.project_unsorted_count = self
        .tasks
        .iter()
        .filter(|task| {
          !is_overview(task) && crate::project_tree::project_group(task, &self.project_input) == crate::project_tree::ProjectGroup::Unsorted
        })
        .count();
      self.tasks.retain(is_overview);
    }
  }

  fn select_report(&mut self, report: &str, data: &str) -> Result<()> {
    let normalized = Self::with_project_defaults(data);
    let data = normalized.as_str();
    let previous_tab = ReportTab::from_report(&self.report);
    if previous_tab != ReportTab::from_report(report) {
      let view = Some(self.report_view());
      match previous_tab {
        ReportTab::Tasks => self.tasks_tab = view,
        ReportTab::Projects => self.projects_tab = view,
        ReportTab::Triage => self.triage_tab = view,
      }
    }
    self.triage_tab_enabled = Self::has_triage_report(data);
    self.report = report.to_string();
    self.config.uda_legends = Config::get_uda_legends(data);
    self.config.uda_project_reports = Config::get_project_reports(data);
    // Pick up edited report settings, keeping the active report by name.
    let active = self.config.uda_project_reports.iter().position(|r| r.name == self.project_report);
    self.apply_project_report(active.unwrap_or(0));
    self.project_filter_before = None;
    self.config.filter = Config::get_filter(data, &self.report)?;
    if !self.config.filter.trim().is_empty() {
      self.config.filter = format!("{} ", self.config.filter.trim());
    }

    self.filter = LineBuffer::with_capacity(MAX_LINE);
    for c in self.config.filter.chars() {
      self.filter.insert(c, 1, &mut self.changes);
    }

    self.task_report_table.export_headers(Some(data), &self.report, &self.task_exe)?;
    self.task_report_info_show = self.config.show_info(report);
    self.current_selection = 0;
    self.current_selection_id = None;
    self.current_selection_uuid = None;
    self.task_table_state.select(None);
    // Until the new export lands, old rows must not receive the new report's
    // shortcut meanings. Ignore any exports still queued for the old report.
    self.tasks.clear();
    self.project_input.clear();
    self.tab_marks_pending = None;
    self.marked.clear();
    self.task_details.clear();
    self.task_details_modified.clear();
    self.report_export_floor = self.job_seq + 1;
    self.export_in_flight = None;
    self.refresh_again = false;
    self.get_context()?;
    Ok(())
  }

  fn report_selected_row_index(&self) -> Option<usize> {
    let fi = self.reports.table_state.current_selection()?;
    self.reports.filtered_indices().get(fi).copied()
  }

  fn toggle_project_filter(&mut self) -> bool {
    let filter = if let Some(before) = self.project_filter_before.take() {
      before
    } else {
      let Some(task) = self.task_current() else { return false };
      let project = task.project().map(ToString::to_string).unwrap_or_default();
      let project = Self::escape(&project.replace('\\', "\\\\"));
      let before = self.filter.as_str().to_string();
      let scoped = if before.trim().is_empty() {
        format!("project:{project}")
      } else {
        format!("({}) project:{project}", before.trim())
      };
      self.project_filter_before = Some(before);
      scoped
    };
    self.filter.update(&filter, filter.len(), &mut self.changes);
    true
  }

  fn restore_report_selection(&mut self, previous_row_index: Option<usize>) {
    let indices = self.reports.filtered_indices();
    let query = self.reports.search.to_lowercase();
    let matches_name = |ri: usize| self.reports.rows[ri].name.to_lowercase().contains(&query);
    let has_name_match = indices.iter().any(|&ri| matches_name(ri));
    let selection = previous_row_index
      .filter(|&ri| !has_name_match || matches_name(ri))
      .and_then(|ri| indices.iter().position(|&filtered_ri| filtered_ri == ri))
      .or_else(|| (!indices.is_empty()).then_some(0));
    self.reports.table_state.select(selection);
  }

  async fn maybe_autoselect_report_menu(&mut self) -> Result<()> {
    if !self.config.uda_report_menu_select_on_move {
      return Ok(());
    }

    if self.error.is_some() {
      self.previous_mode = Some(self.mode.clone());
      self.mode = Mode::Tasks(Action::Error);
      return Ok(());
    }

    let data = Self::task_show_output(&self.task_exe)?;
    match self.report_select(&data) {
      Ok(true) => self.update(true).await?,
      Ok(false) => {}
      Err(e) => {
        self.error = Some(e.to_string());
      }
    }

    Ok(())
  }

  async fn activate_report_menu_selection(&mut self, force_close: bool) -> Result<()> {
    if self.error.is_some() {
      self.previous_mode = Some(self.mode.clone());
      self.mode = Mode::Tasks(Action::Error);
      return Ok(());
    }

    let data = Self::task_show_output(&self.task_exe)?;
    match self.report_select(&data) {
      Ok(true) => {
        self.update(true).await?;
        if force_close || self.config.uda_report_menu_close_on_select {
          self.mode = Mode::Tasks(Action::Report);
        }
      }
      Ok(false) => {}
      Err(e) => {
        self.error = Some(e.to_string());
        self.mode = Mode::Tasks(Action::Error);
      }
    }
    Ok(())
  }

  fn task_show_output(task_exe: &str) -> Result<String> {
    let output = std::process::Command::new(task_exe)
      .arg("rc.color=off")
      .arg("rc._forcecolor=off")
      .arg("rc.defaultwidth=0")
      .arg("show")
      .output()
      .context("Unable to run `task show`.")?;
    if !output.status.success() {
      return Err(anyhow!(
        "Unable to read task configuration: {}",
        String::from_utf8_lossy(&output.stderr).trim()
      ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
  }

  pub fn task_report_top(&mut self) {
    if self.project_row_count() == 0 {
      return;
    }
    self.current_selection = 0;
    self.current_selection_id = None;
    self.current_selection_uuid = None;
  }

  pub fn task_report_bottom(&mut self) {
    if self.project_row_count() == 0 {
      return;
    }
    self.current_selection = self.project_row_count() - 1;
    self.current_selection_id = None;
    self.current_selection_uuid = None;
  }

  pub fn task_report_next(&mut self) {
    if self.project_row_count() == 0 {
      return;
    }
    let i = {
      if self.current_selection >= self.project_row_count() - 1 {
        if self.config.uda_task_report_looping {
          0
        } else {
          self.current_selection
        }
      } else {
        self.current_selection + 1
      }
    };
    self.current_selection = i;
    self.current_selection_id = None;
    self.current_selection_uuid = None;
  }

  pub fn task_report_previous(&mut self) {
    if self.project_row_count() == 0 {
      return;
    }
    let i = {
      if self.current_selection == 0 {
        if self.config.uda_task_report_looping {
          self.project_row_count() - 1
        } else {
          0
        }
      } else {
        self.current_selection - 1
      }
    };
    self.current_selection = i;
    self.current_selection_id = None;
    self.current_selection_uuid = None;
  }

  pub fn task_report_next_page(&mut self) {
    if self.project_row_count() == 0 {
      return;
    }
    let i = {
      if self.current_selection == self.project_row_count() - 1 {
        if self.config.uda_task_report_looping {
          0
        } else {
          self.project_row_count() - 1
        }
      } else {
        std::cmp::min(
          self
            .current_selection
            .checked_add(self.task_report_height as usize)
            .unwrap_or(self.project_row_count() - 1),
          self.project_row_count() - 1,
        )
      }
    };
    self.current_selection = i;
    self.current_selection_id = None;
    self.current_selection_uuid = None;
  }

  pub fn task_report_previous_page(&mut self) {
    if self.project_row_count() == 0 {
      return;
    }
    let i = {
      if self.current_selection == 0 {
        if self.config.uda_task_report_looping {
          self.project_row_count() - 1
        } else {
          0
        }
      } else {
        self.current_selection.saturating_sub(self.task_report_height as usize)
      }
    };
    self.current_selection = i;
    self.current_selection_id = None;
    self.current_selection_uuid = None;
  }

  pub fn task_report_jump(&mut self) -> Result<()> {
    if self.tasks.is_empty() {
      return Ok(());
    }
    let i = self.command.as_str().parse::<usize>()?;
    if let Some(task) = self.task_by_id(i as u64) {
      let j = self.task_index_by_uuid(*task.uuid()).unwrap_or_default();
      self.current_selection = j;
      self.current_selection_id = None;
      self.current_selection_uuid = None;
      Ok(())
    } else {
      Err(anyhow!("Cannot locate task id {} in report", i))
    }
  }

  fn get_task_database_mtime(&self) -> Result<SystemTime> {
    let data_dir = shellexpand::tilde(&self.config.data_location);
    let database_path = Path::new(data_dir.as_ref()).join("taskchampion.sqlite3");

    let metadata = fs::metadata(database_path).context("Fetching the metadate of the task database failed")?;
    let mtime = metadata
      .modified()
      .context("Could not get mtime of task database, but fetching metadata succeeded")?;

    Ok(mtime)
  }

  pub fn tasks_changed_since(&mut self, prev: Option<SystemTime>) -> Result<bool> {
    if let Some(prev) = prev {
      let now = SystemTime::now();
      // Debounce: with active hooks the DB mtime can change several times per second.
      // Re-exporting on every Tick blocks the UI thread (~170ms here) and causes
      // navigation lag. Coalesce rapid changes into one export.
      let min_interval = Duration::from_millis(self.config.uda_refresh_debounce_millis);
      if now.duration_since(prev).unwrap_or_default() < min_interval {
        return Ok(false);
      }
      let mtime = self.get_task_database_mtime()?;
      if mtime > prev {
        Ok(true)
      } else {
        // Safety cap for unexpected clock shifts (cannot use Instant since we
        // compare against a file mtime). Kept long to avoid periodic hitches.
        let max_delta = Duration::from_secs(600);
        Ok(now.duration_since(prev)? > max_delta)
      }
    } else {
      Ok(true)
    }
  }

  pub fn export_all_tasks(&mut self) -> Result<()> {
    let mut task = std::process::Command::new(&self.task_exe);

    task
      .arg("rc.json.array=on")
      .arg("rc.confirmation=off")
      .arg("rc.json.depends.array=on")
      .arg("rc.color=off")
      .arg("rc._forcecolor=off");
    // .arg("rc.verbose:override=false");

    task.arg("export");

    task.arg("all");

    info!("Running `{:?}`", task);
    let output = task.output()?;
    let data = String::from_utf8_lossy(&output.stdout);
    let error = String::from_utf8_lossy(&output.stderr);

    if output.status.success() {
      let imported = import(data.as_bytes());
      match imported {
        Ok(imported) => {
          self.all_tasks = imported;
          info!("Imported {} tasks", self.tasks.len());
          self.error = None;
          if self.mode == Mode::Tasks(Action::Error) {
            self.mode = self.previous_mode.clone().unwrap_or(Mode::Tasks(Action::Report));
            self.previous_mode = None;
          }
        }
        Err(err) => {
          self.error = Some(format!("Unable to parse output of `{:?}`:\n`{:?}`\n\n{}", task, data, err));
          self.mode = Mode::Tasks(Action::Error);
          debug!("Unable to parse output: {:?}", data);
          debug!("Error: {:?}", err);
        }
      }
    } else {
      self.error = Some(format!("Cannot run `{:?}` - ({}) error:\n{}", task, output.status, error));
    }

    Ok(())
  }

  pub fn export_tasks(&mut self) -> Result<()> {
    let mut task = self.export_command();
    info!("Running `{:#?}`", task);
    let output = task.output()?;
    self.apply_export(&format!("{:?}", task), &output);
    Ok(())
  }

  fn export_command(&self) -> std::process::Command {
    let mut task = std::process::Command::new(&self.task_exe);

    task
      .arg("rc.json.array=on")
      .arg("rc.confirmation=off")
      .arg("rc.json.depends.array=on")
      .arg("rc.color=off")
      .arg("rc._forcecolor=off");
    if let Some(context) = self.config.uda_report_contexts.get(&self.report) {
      task.arg(format!("rc.context={context}"));
    }
    // .arg("rc.verbose:override=false");

    // This is already one argv value. A shell parse would corrupt project names
    // or filters containing apostrophes.
    let filter = if self.report == "myprojects" {
      // Taskwarrior only recognizes a custom report when it has columns.
      // These columns are for export validation; the Projects tab renders its
      // own structured columns without writing the user's taskrc.
      task.arg("rc.report.myprojects.columns=id,description");
      format!("( {} ) or ( status:pending +piotr -linear_triage )", self.filter.trim())
    } else {
      self.filter.trim().to_string()
    };
    let export_report = if crate::handoff_board::is_handoffs(&self.report) {
      "handoffs"
    } else {
      &self.report
    };
    add_report_filter(&mut task, export_report, &filter);

    if !self.current_context_filter.trim().is_empty() && self.task_version >= *TASKWARRIOR_VERSION_SUPPORTED {
      if let Some(args) = shlex::split(&self.current_context_filter) {
        for arg in args {
          task.arg(arg);
        }
      }
    } else if !self.current_context_filter.trim().is_empty() {
      task.arg(format!("'\\({}\\)'", self.current_context_filter));
    }

    task.arg("export");

    if self.task_version >= *TASKWARRIOR_VERSION_SUPPORTED {
      task.arg(export_report);
    }

    task
  }

  fn apply_export(&mut self, task: &str, output: &std::process::Output) {
    let data = String::from_utf8_lossy(&output.stdout);
    let error = String::from_utf8_lossy(&output.stderr);

    if output.status.success() {
      let imported = import(data.as_bytes());
      match imported {
        Ok(mut imported) => {
          // Rows removed optimistically stay hidden until an export that ran
          // after their write arrives; see JobResult::Export.
          if !self.hidden_tasks.is_empty() {
            imported.retain(|t| !self.hidden_tasks.contains_key(t.uuid()));
          }
          if crate::handoff_board::is_handoffs(&self.report) {
            crate::handoff_board::arrange(&mut imported, &self.report);
          }
          self.tasks = if self.report == "myprojects" {
            if !self.project_input.is_empty() {
              self.project_jumped.extend(crate::project_tree::jumped(&self.project_input, &imported));
            }
            self.project_jumped.retain(|uuid| imported.iter().any(|task| task.uuid() == uuid));
            self.project_input = imported.clone();
            crate::project_tree::arrange(imported, &self.project_options)
          } else {
            imported
          };
          if self.report == "myprojects" {
            self.apply_project_zoom();
          }
          if let Some(mut marked) = self.tab_marks_pending.take() {
            marked.retain(|uuid| self.tasks.iter().any(|task| task.uuid() == uuid));
            self.marked = marked;
            if !self.marked.is_empty() {
              self.task_table_state.multiple_selection();
            }
          }
          info!("Imported {} tasks", self.tasks.len());
          self.error = None;
          if self.mode == Mode::Tasks(Action::Error) {
            self.mode = self.previous_mode.clone().unwrap_or(Mode::Tasks(Action::Report));
            self.previous_mode = None;
          }
        }
        Err(err) => {
          self.error = Some(format!("Unable to parse output of `{}`:\n`{:?}`", task, data));
          self.mode = Mode::Tasks(Action::Error);
          debug!("Unable to parse output:\n\n{}", data);
          debug!("Error: {:?}", err);
        }
      }
    } else {
      self.error = Some(format!("Cannot run `{}` - ({}) error:\n{}", task, output.status, error));
    }
  }

  pub fn selected_task_uuids(&self) -> Vec<Uuid> {
    let selected = match self.task_table_state.mode() {
      TableMode::SingleSelection => vec![self.current_selection],
      TableMode::MultipleSelection => self.task_table_state.marked().copied().collect::<Vec<usize>>(),
    };

    let mut task_uuids = vec![];

    for s in selected {
      if let Some(task) = self.tasks.get(s) {
        task_uuids.push(*task.uuid());
      }
    }

    task_uuids
  }

  fn actionable_task_uuids(&self) -> Result<Vec<Uuid>, String> {
    let selected = self.selected_task_uuids();
    if selected.is_empty() {
      return Err("Select a task first.".into());
    }
    if self.tasks.iter().any(|task| selected.contains(task.uuid()) && is_overview(task)) {
      return Err("Project overview rows cannot be started, completed or deleted. Press b to open the overview.".into());
    }
    Ok(selected)
  }

  pub fn task_subprocess(&mut self) -> Result<(), String> {
    self.wait_for_writes();
    let task_uuids = if self.tasks.is_empty() { vec![] } else { self.selected_task_uuids() };

    let shell = self.command.as_str();

    let r = match shlex::split(shell) {
      Some(cmd) => {
        if cmd.is_empty() {
          Err(format!("Shell command empty: {}", shell))
        } else {
          // first argument must be a binary
          let mut command = std::process::Command::new(&cmd[0]);
          // remaining arguments are args
          for (i, s) in cmd.iter().enumerate() {
            if i == 0 {
              continue;
            }
            command.arg(s);
          }
          let output = command.output();
          match output {
            Ok(o) => {
              let output = String::from_utf8_lossy(&o.stdout);
              if !output.is_empty() {
                Err(format!(
                  "Shell command `{}` ran successfully but printed the following output:\n\n{}\n\nSuppress output of shell commands to prevent the error prompt from showing up.",
                  shell, output
                ))
              } else {
                Ok(())
              }
            }
            Err(_) => Err(format!("Shell command `{}` exited with non-zero output", shell)),
          }
        }
      }
      None => Err(format!("Cannot run subprocess. Unable to shlex split `{}`", shell)),
    };

    if let [uuid] = task_uuids.as_slice() {
      self.current_selection_uuid = Some(*uuid);
    }

    r
  }

  pub fn task_log(&mut self) -> Result<(), String> {
    let mut command = std::process::Command::new(&self.task_exe);

    command.arg(QUIET).arg("log");

    let shell = self.command.as_str();

    match shlex::split(shell) {
      Some(cmd) => {
        command.args(cmd);
        self.queue_write(TaskWrite::new("Log", false, Select::Nothing, (command, None)), &[]);
        Ok(())
      }
      None => Err(format!("Unable to run `{:?}`: shlex::split(`{}`) failed.", command, shell)),
    }
  }

  pub fn task_background(&mut self) {
    let shell = self.config.uda_background_process.clone();
    if shell.is_empty() {
      return;
    }
    let shell = shellexpand::tilde(&shell).into_owned();
    let period = self.config.uda_background_process_period;
    std::thread::spawn(move || {
      loop {
        std::thread::sleep(Duration::from_secs(period as u64));
        match shlex::split(&shell) {
          Some(cmd) => {
            let mut command = std::process::Command::new(&cmd[0]);
            for s in cmd.iter().skip(1) {
              command.arg(s);
            }
            if let Ok(output) = command.output() {
              if !output.status.success() {
                break;
              }
            } else {
              break;
            }
          }
          None => break,
        };
      }
    });
  }

  // The shortcut's command line with the selected tasks' UUIDs appended.
  fn shortcut_shell(&self, s: usize) -> Result<String, String> {
    let shell = &self.config.uda_shortcuts[s];

    if shell.is_empty() {
      return Err("Trying to run empty shortcut.".to_string());
    }

    let task_uuids = if self.tasks.is_empty() { vec![] } else { self.selected_task_uuids() };

    let shell = format!(
      "{} {}",
      shell,
      task_uuids.iter().map(ToString::to_string).collect::<Vec<String>>().join(" ")
    );

    Ok(shellexpand::tilde(&shell).into_owned())
  }

  // A shortcut listed in uda.taskwarrior-tui.shortcuts.background runs in the
  // write queue: the TUI keeps the terminal and the next key, and the shortcut
  // still runs after every write queued before it.
  fn task_shortcut_background(&mut self, s: usize) -> Result<(), String> {
    let command = self.shortcut_command(s)?;
    self.queue_write(TaskWrite::new("Shortcut", true, Select::Nothing, (command, None)), &[]);

    if !self.config.uda_task_report_jump_to_task_on_modify {
      self.selection_follow = false;
    }

    Ok(())
  }

  fn handoff_navigation_command(&self) -> Option<std::process::Command> {
    let task = self.tasks.get(self.current_selection)?;
    if !task.tags().as_ref().is_some_and(|tags| tags.iter().any(|tag| tag == "piotr")) {
      return None;
    }
    let mut command = std::process::Command::new(dirs::home_dir()?.join("dev/dotfiles/scripts/__handoff_navigate.sh"));
    command.arg(task.uuid().to_string()).stdin(std::process::Stdio::null());
    Some(command)
  }

  fn handoff_floater_toggle_command(&self) -> Option<std::process::Command> {
    let task = self.tasks.get(self.current_selection)?;
    let mut command = std::process::Command::new(dirs::home_dir()?.join("dev/dotfiles/scripts/__handoff_floater.sh"));
    command
      .arg("toggle")
      .arg(task.uuid().to_string())
      .arg(std::env::var("TMUX_PANE").unwrap_or_default());
    if let Some((selected, y)) = self.handoff_selected_row_y
      && selected == self.current_selection
    {
      command.arg(y.to_string());
    }
    if self.report == "myprojects" {
      command.args(["--layout", "project"]);
    }
    command.stdin(std::process::Stdio::null());
    Some(command)
  }

  // Tab hands the keyboard to an open brief pane; the pane's own Tab hands it
  // back. The script does nothing when no brief is open.
  fn brief_focus_command(&self) -> Option<std::process::Command> {
    let uuid = self.tasks.get(self.current_selection).map(|task| task.uuid().to_string());
    let mut command = std::process::Command::new(dirs::home_dir()?.join("dev/dotfiles/scripts/__handoff_floater.sh"));
    command
      .arg("focus")
      .arg(uuid.unwrap_or_default())
      .arg(std::env::var("TMUX_PANE").unwrap_or_default())
      .stdin(std::process::Stdio::null());
    Some(command)
  }

  fn gordon_command(&self) -> Result<std::process::Command, String> {
    let args = shlex::split(&self.config.uda_gordon_command)
      .filter(|args| !args.is_empty())
      .ok_or_else(|| "Configure uda.taskwarrior-tui.gordon.command with a valid command first.".to_string())?;
    let task = self.task_current().ok_or_else(|| "Select a task to send to Gordon.".to_string())?;
    let program = shellexpand::tilde(&args[0]);
    let mut command = std::process::Command::new(program.as_ref());
    command
      .args(&args[1..])
      .arg(task.uuid().to_string())
      .env("TASKWARRIOR_TUI_REPORT", &self.report)
      .env("TASKWARRIOR_TUI_VIEW_VERSION", "4")
      .stdin(std::process::Stdio::null());
    Ok(command)
  }

  fn answer_command(&self) -> Result<std::process::Command, String> {
    let args = shlex::split(&self.config.uda_answer_command)
      .filter(|args| !args.is_empty())
      .ok_or_else(|| "Configure uda.taskwarrior-tui.answer.command with a valid command first.".to_string())?;
    let task = self.task_current().ok_or_else(|| "Select a task to ask about.".to_string())?;
    let program = shellexpand::tilde(&args[0]);
    let mut command = std::process::Command::new(program.as_ref());
    command
      .args(&args[1..])
      .arg(task.uuid().to_string())
      .env("TASKWARRIOR_TUI_REPORT", &self.report)
      .env("TASKWARRIOR_TUI_VIEW_VERSION", "4")
      .stdin(std::process::Stdio::null());
    Ok(command)
  }

  fn task_sync_issue(&mut self) -> Result<(), String> {
    self.task_sync_issue_labeled(None)
  }

  // label replaces the issue id in the footer's sync status.
  fn task_sync_issue_labeled(&mut self, label: Option<String>) -> Result<(), String> {
    let task = self.task_current().ok_or_else(|| "Select a task to sync.".to_string())?;
    let nonempty = |name: &str| matches!(task.uda().get(name), Some(UDAValue::Str(value)) if !value.trim().is_empty());
    let source_issue = has_tag(&task, "view")
      && (nonempty("view_issue")
        || matches!(task.uda().get("view_key"), Some(UDAValue::Str(key)) if key.strip_prefix("issue:").is_some_and(|id| !id.trim().is_empty())));
    let explicit_header = matches!(task.uda().get("view_kind"), Some(UDAValue::Str(kind)) if kind == "project")
      || matches!(task.uda().get("view_key"), Some(UDAValue::Str(key)) if key.starts_with("standing:") || key.starts_with("local:"));
    if explicit_header || (is_overview(&task) && !source_issue) {
      return Err("Project headers cannot be synced as issues.".into());
    }
    if !nonempty("linear_issue_id") && !source_issue {
      return Err("Selected task has no linked Linear issue.".into());
    }
    let args = shlex::split(&self.config.uda_sync_issue_command)
      .filter(|args| !args.is_empty())
      .ok_or_else(|| "Configure uda.taskwarrior-tui.sync-issue.command with a valid command first.".to_string())?;
    let program = shellexpand::tilde(&args[0]);
    let mut command = std::process::Command::new(program.as_ref());
    command.args(&args[1..]).arg(task.uuid().to_string()).stdin(std::process::Stdio::null());
    let issue = ["linear_issue_id", "view_issue"]
      .iter()
      .find_map(|name| match task.uda().get(*name) {
        Some(UDAValue::Str(value)) if !value.trim().is_empty() => Some(value.trim().to_string()),
        _ => None,
      })
      .or_else(|| match task.uda().get("view_key") {
        Some(UDAValue::Str(key)) => key.strip_prefix("issue:").filter(|key| !key.trim().is_empty()).map(str::to_string),
        _ => None,
      })
      .unwrap_or_else(|| task.uuid().to_string());
    self.sync_status = Some((self.job_seq + 1, label.unwrap_or(issue), None));
    self.queue_write(TaskWrite::new("Sync issue", true, Select::Nothing, (command, None)), &[]);
    Ok(())
  }

  async fn linear_triage(&mut self, action: &str) -> Result<(), String> {
    let task = self.task_current().ok_or_else(|| "Select a Linear issue first.".to_string())?;
    let issue = match task.uda().get("linear_issue_id") {
      Some(UDAValue::Str(value)) if !value.trim().is_empty() => value.trim(),
      _ => return Err("Selected task has no linked Linear issue.".into()),
    };
    self.run_linear_action(action, issue, &task).await
  }

  fn linked_linear_issue(task: &Task) -> Option<&str> {
    let uda = |name| match task.uda().get(name) {
      Some(UDAValue::Str(value)) if !value.trim().is_empty() => Some(value.trim()),
      _ => None,
    };
    let view_key = uda("view_key");
    if uda("view_kind") == Some("project") || view_key.is_some_and(|key| key.starts_with("standing:") || key.starts_with("local:")) {
      return None;
    }
    uda("linear_issue_id").or_else(|| {
      if !has_tag(task, "view") {
        return None;
      }
      uda("view_issue").or_else(|| view_key?.strip_prefix("issue:").map(str::trim).filter(|issue| !issue.is_empty()))
    })
  }

  async fn zoom_task_details(&mut self) {
    if let Some(task) = self.task_current()
      && let Some(issue) = Self::linked_linear_issue(&task)
    {
      if let Err(error) = self.run_linear_action("details", issue, &task).await {
        self.error = Some(error);
        self.mode = Mode::Tasks(Action::Error);
      }
    } else {
      self.task_report_info_show = !self.task_report_info_show;
    }
  }

  async fn run_linear_action(&mut self, action: &str, issue: &str, task: &Task) -> Result<(), String> {
    // assign writes one line here once Linear confirms the change.
    let outcome = std::env::temp_dir().join(format!("taskwarrior-tui-triage-{}.txt", Uuid::new_v4()));
    let mut command = self.linear_triage_command(action, issue, task, &outcome);
    self.wait_for_writes();
    self.pause_tui().await.map_err(|e| e.to_string())?;
    let status = command.status();
    self.resume_tui().await.map_err(|e| e.to_string())?;
    let operation = if action == "details" {
      "Linear details"
    } else {
      let label = std::fs::read_to_string(&outcome).ok();
      let _ = std::fs::remove_file(&outcome);
      self.sync_after_triage(label)?;
      "Linear Triage"
    };
    match status {
      Ok(status) if status.success() => Ok(()),
      Ok(status) => Err(format!("{operation} failed ({status}).")),
      Err(error) => Err(format!("Could not start {operation}: {error}")),
    }
  }

  fn linear_triage_command(&self, action: &str, issue: &str, task: &Task, outcome: &std::path::Path) -> std::process::Command {
    let mut command = std::process::Command::new("python3");
    command.arg("-c").arg(include_str!("../scripts/linear_triage.py")).arg(action).arg(issue);
    if action != "details" {
      command.arg(outcome).arg(task.description());
    }
    command
  }

  // A confirmed assignment syncs the selected task in the background, so the
  // footer shows the change and the row leaves Triage once the sync lands.
  fn sync_after_triage(&mut self, label: Option<String>) -> Result<(), String> {
    match label.as_deref().map(str::trim).filter(|label| !label.is_empty()) {
      Some(label) => self.task_sync_issue_labeled(Some(label.to_string())),
      None => Ok(()),
    }
  }

  fn task_send_gordon(&mut self) -> Result<(), String> {
    let command = self.gordon_command()?;
    self.queue_write(TaskWrite::new("Gordon", true, Select::Nothing, (command, None)), &[]);
    Ok(())
  }

  fn task_send_answer(&mut self) -> Result<(), String> {
    let command = self.answer_command()?;
    self.queue_write(TaskWrite::new("Answer", true, Select::Nothing, (command, None)), &[]);
    Ok(())
  }

  // Construct both kinds of shortcut with the same report context.
  fn shortcut_command(&self, s: usize) -> Result<std::process::Command, String> {
    let shell = self.shortcut_shell(s)?;
    let Some(cmd) = shlex::split(&shell).filter(|cmd| !cmd.is_empty()) else {
      return Err(format!("Unable to run shortcut number {}: shlex::split(`{}`) failed.", s, shell));
    };
    let mut command = std::process::Command::new(&cmd[0]);
    command.args(&cmd[1..]);
    command.env("TASKWARRIOR_TUI_REPORT", &self.report);
    command.env("TASKWARRIOR_TUI_VIEW_VERSION", "4");
    Ok(command)
  }

  pub async fn task_shortcut(&mut self, s: usize) -> Result<(), String> {
    if self.config.uda_shortcuts_background.contains(&s) {
      return self.task_shortcut_background(s);
    }

    self.wait_for_writes();

    let mut command = self.shortcut_command(s)?;

    // A private request file lets a foreground shortcut select a report without
    // replacing the terminal process or changing Taskwarrior's global context.
    let request_dir = std::env::temp_dir().join(format!("taskwarrior-tui-report-{}", Uuid::new_v4()));
    fs::create_dir(&request_dir).map_err(|e| e.to_string())?;
    let request_file = request_dir.join("report");
    if let Err(error) = fs::write(&request_file, "") {
      let _ = fs::remove_dir(&request_dir);
      return Err(error.to_string());
    }
    command.env("TASKWARRIOR_TUI_REPORT_REQUEST", &request_file);

    self.pause_tui().await.unwrap();

    let r = match command.spawn() {
      Ok(child) => {
        let output = child.wait_with_output();
        match output {
          Ok(o) => {
            if o.status.success() {
              Ok(())
            } else {
              Err(format!(
                "Unable to run shortcut {}. Status Code: {} - stdout: {} stderr: {}",
                s,
                o.status.code().unwrap_or_default(),
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr),
              ))
            }
          }
          Err(err) => Err(format!("Shortcut {s} failed to wait with output: {err}")),
        }
      }
      Err(err) => Err(format!("Unable to spawn shortcut number {s}: {err}")),
    };

    if !self.config.uda_task_report_jump_to_task_on_modify {
      self.selection_follow = false;
    }

    self.resume_tui().await.unwrap();

    let requested_report = fs::read_to_string(&request_file);
    let _ = fs::remove_file(&request_file);
    let _ = fs::remove_dir(&request_dir);
    if r.is_ok()
      && let Ok(report) = requested_report
      && !report.trim().is_empty()
    {
      self.apply_report_request(report.trim())?;
    }

    r
  }

  fn apply_report_request(&mut self, report: &str) -> Result<(), String> {
    let data = Self::task_show_output(&self.task_exe).map_err(|e| e.to_string())?;
    self.reports.update_data(&self.report, &data);
    if !self.reports.rows.iter().any(|row| row.name == report) {
      return Err(format!("Unknown requested report: {report}"));
    }
    self.select_report(report, &data).map_err(|e| e.to_string())?;
    self.dirty = true;
    Ok(())
  }

  fn normalize_modify_attributes(args: &mut [String], attributes: &str) {
    for arg in args {
      if let Some((name, value)) = arg.split_once(':') {
        let lower = name.to_ascii_lowercase();
        if name != lower && attributes.lines().any(|attribute| attribute.trim() == lower) {
          *arg = format!("{lower}:{value}");
        }
      }
    }
  }

  pub fn task_modify(&mut self) -> Result<(), String> {
    if self.tasks.is_empty() {
      return Ok(());
    }

    let task_uuids = self.selected_task_uuids();

    let shell = self.modify.as_str().to_string();

    let r = match shlex::split(&shell) {
      Some(mut cmd) => {
        if cmd.iter().any(|arg| {
          arg
            .split_once(':')
            .is_some_and(|(name, _)| name.bytes().any(|byte| byte.is_ascii_uppercase()))
        }) {
          let output = std::process::Command::new(&self.task_exe)
            .arg("_columns")
            .output()
            .map_err(|e| format!("Cannot query task attributes: {e}"))?;
          if !output.status.success() {
            return Err(format!("Cannot query task attributes: {}", String::from_utf8_lossy(&output.stderr)));
          }
          Self::normalize_modify_attributes(&mut cmd, &String::from_utf8_lossy(&output.stdout));
        }
        let after = [vec!["modify".to_string()], cmd].concat();
        let cmd = self.task_command(&NO_PROMPTS, &task_uuids, &after);
        self.queue_write(TaskWrite::new("Modify", true, Select::Nothing, cmd), &[]);
        Ok(())
      }
      None => Err(format!("Cannot shlex split `{}`", shell)),
    };

    if !self.config.uda_task_report_jump_to_task_on_modify {
      self.selection_follow = false;
    }

    r
  }

  pub fn task_annotate(&mut self) -> Result<(), String> {
    if self.tasks.is_empty() {
      return Ok(());
    }

    let task_uuids = self.selected_task_uuids();

    let shell = self.command.as_str().to_string();

    let r = match shlex::split(&shell) {
      Some(cmd) => {
        let after = [vec!["annotate".to_string()], cmd].concat();
        let cmd = self.task_command(&NO_PROMPTS, &task_uuids, &after);
        self.queue_write(TaskWrite::new("Annotate", true, Select::Nothing, cmd), &[]);
        Ok(())
      }
      None => Err(format!("Cannot shlex split `{}`", shell)),
    };

    if let [uuid] = task_uuids.as_slice() {
      self.current_selection_uuid = Some(*uuid);
    }
    r
  }

  pub fn task_add(&mut self) -> Result<(), String> {
    let mut command = std::process::Command::new(&self.task_exe);
    // new-id keeps the "Created task N." line jump-on-add reads and drops the
    // project footnote.
    command.arg("rc.verbose=new-id").arg("add");

    let shell = self.command.as_str();

    match shlex::split(shell) {
      Some(cmd) => {
        command.args(cmd);
        self.queue_write(TaskWrite::new("Add", true, Select::CreatedTask, (command, None)), &[]);
        Ok(())
      }
      None => Err(format!("Unable to run `{:?}`: shlex::split(`{}`) failed.", command, shell)),
    }
  }

  async fn task_start_stop_or_shortcut(&mut self) -> Result<(), String> {
    // A project header has nothing to start; s opens its brief, as b does.
    if self.report == "myprojects"
      && self.marked.is_empty()
      && self.task_current().is_some_and(|task| is_overview(&task) && task.start().is_none())
      && let Some(command) = self.handoff_floater_toggle_command()
    {
      self.queue_write(TaskWrite::new("Brief", true, Select::Nothing, (command, None)), &[]);
      return Ok(());
    }
    let selected = self.selected_task_uuids();
    let selected = if selected
      .iter()
      .all(|uuid| self.task_by_uuid(*uuid).is_some_and(|task| task.start().is_some()))
      && !selected.is_empty()
    {
      selected
    } else {
      self.actionable_task_uuids()?
    };
    if self.report == "myprojects"
      && let Some(shortcut) = self
        .tasks
        .iter()
        .filter(|task| selected.contains(task.uuid()))
        .find_map(crate::project_tree::start_shortcut)
    {
      if selected.len() != 1 {
        return Err("Select one task to open its source, work dialog or agent session.".into());
      }
      return self.task_shortcut(shortcut).await;
    }
    self.task_start_stop()
  }

  pub fn task_start_stop(&mut self) -> Result<(), String> {
    if self.tasks.is_empty() {
      return Ok(());
    }

    let selected = self.selected_task_uuids();
    let task_uuids = if !selected.is_empty()
      && selected
        .iter()
        .all(|uuid| self.task_by_uuid(*uuid).is_some_and(|task| task.start().is_some()))
    {
      selected
    } else {
      self.actionable_task_uuids()?
    };

    for task_uuid in &task_uuids {
      let command = match self.task_by_uuid(*task_uuid) {
        Some(t) if t.start().is_some() => "stop",
        _ => "start",
      };

      let mut cmd = self.task_command(&[QUIET], &[*task_uuid], &[command.to_string()]);
      if command == "stop" && self.task_by_uuid(*task_uuid).is_some_and(|task| has_tag(&task, "piotr")) {
        cmd.0.env("HANDOFF_SWITCH", "1");
        if let Some(retry) = &mut cmd.1 {
          retry.env("HANDOFF_SWITCH", "1");
        }
      }
      self.queue_write(TaskWrite::new("Start/stop", false, Select::Nothing, cmd), &[]);
    }

    if let [uuid] = task_uuids.as_slice() {
      self.current_selection_uuid = Some(*uuid);
    }

    Ok(())
  }

  pub fn task_quick_tag(&mut self) -> Result<(), String> {
    let tag_name = &self.config.uda_quick_tag_name.clone();
    let ptag_name = format!("+{}", tag_name);
    let ntag_name = format!("-{}", tag_name);
    if self.tasks.is_empty() {
      return Ok(());
    }

    let task_uuids = self.selected_task_uuids();

    for task_uuid in &task_uuids {
      if let Some(task) = self.task_by_uuid(*task_uuid) {
        let mut tag_to_set = &ptag_name;
        for tag in task.tags().unwrap() {
          if tag == tag_name {
            tag_to_set = &ntag_name;
          }
        }

        let cmd = self.task_command(&[QUIET], &[*task_uuid], &["modify".to_string(), tag_to_set.clone()]);
        self.queue_write(TaskWrite::new("Quick tag", false, Select::Nothing, cmd), &[]);
      }
    }

    if let [uuid] = task_uuids.as_slice() {
      self.current_selection_uuid = Some(*uuid);
    }

    Ok(())
  }

  pub fn task_delete(&mut self) -> Result<(), String> {
    if self.tasks.is_empty() {
      return Ok(());
    }

    let task_uuids = self.actionable_task_uuids()?;

    let cmd = self.task_command(&NO_PROMPTS, &task_uuids, &["delete".to_string()]);
    self.queue_write(TaskWrite::new("Delete", false, Select::Nothing, cmd), &task_uuids);
    self.current_selection_uuid = None;
    self.current_selection_id = None;
    Ok(())
  }

  pub fn task_done(&mut self) -> Result<(), String> {
    if self.tasks.is_empty() {
      return Ok(());
    }
    let task_uuids = self.actionable_task_uuids()?;
    let cmd = self.task_command(&NO_PROMPTS, &task_uuids, &["done".to_string()]);
    self.queue_write(TaskWrite::new("Done", false, Select::Nothing, cmd), &task_uuids);
    self.current_selection_uuid = None;
    self.current_selection_id = None;
    Ok(())
  }

  pub fn task_priority(&mut self, priority: &str) -> Result<(), String> {
    if self.tasks.is_empty() {
      return Ok(());
    }
    let task_uuids = self.selected_task_uuids();
    let after = ["modify".to_string(), format!("priority:{}", priority)];
    let cmd = self.task_command(&NO_PROMPTS, &task_uuids, &after);
    self.queue_write(TaskWrite::new("Modify priority", false, Select::Nothing, cmd), &[]);
    self.current_selection_uuid = None;
    self.current_selection_id = None;
    Ok(())
  }

  pub fn task_undo(&mut self) -> Result<(), String> {
    let mut cmd = std::process::Command::new(&self.task_exe);
    cmd.arg("rc.confirmation=off").arg(QUIET).arg("undo");
    self.queue_write(TaskWrite::new("Undo", false, Select::UndoneTask, (cmd, None)), &[]);
    Ok(())
  }

  pub fn task_duplicate(&mut self) -> Result<(), String> {
    if self.tasks.is_empty() {
      return Ok(());
    }

    let task_uuids = self.selected_task_uuids();

    let cmd = self.task_command(&NO_PROMPTS, &task_uuids, &["duplicate".to_string()]);
    self.queue_write(TaskWrite::new("Duplicate", true, Select::Nothing, cmd), &[]);

    if let [uuid] = task_uuids.as_slice() {
      self.current_selection_uuid = Some(*uuid);
    }

    Ok(())
  }

  pub async fn task_edit(&mut self) -> Result<(), String> {
    self.wait_for_writes();
    if self.tasks.is_empty() {
      return Ok(());
    }

    self.pause_tui().await.unwrap();

    let selected = self.current_selection;
    let task_uuid = *self.tasks[selected].uuid();
    // Filtered as in task_command, but with the id taskwarrior holds now: the
    // table's id can predate the writes just run.
    let task_id = std::process::Command::new(&self.task_exe)
      .arg("_get")
      .arg(format!("{}.id", task_uuid))
      .output()
      .ok()
      .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u64>().ok())
      .unwrap_or_default();
    let filter = if task_id > 0 {
      vec![task_id.to_string(), format!("uuid:{}", task_uuid)]
    } else {
      vec![task_uuid.to_string()]
    };

    let r = std::process::Command::new(&self.task_exe).args(&filter).arg("edit").spawn();

    let r = match r {
      Ok(child) => {
        let output = child.wait_with_output();
        match output {
          Ok(output) => {
            if output.status.success() {
              Ok(())
            } else {
              Err(format!(
                "`task edit` for task `{}` failed. {}{}",
                task_uuid,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
              ))
            }
          }
          Err(err) => Err(format!("Cannot run `task edit` for task `{}`. {}", task_uuid, err)),
        }
      }
      _ => Err(format!(
        "Cannot start `task edit` for task `{}`. Check documentation for more information",
        task_uuid
      )),
    };

    self.current_selection_uuid = Some(task_uuid);

    self.resume_tui().await.unwrap();

    r
  }

  pub fn task_current(&self) -> Option<Task> {
    self.tasks.get(self.current_selection).cloned()
  }

  pub fn update_tags(&mut self) {
    let tasks = &mut self.tasks;

    // dependency scan
    for l_i in 0..tasks.len() {
      let default_deps = vec![];
      let deps = tasks[l_i].depends().unwrap_or(&default_deps).clone();
      add_tag(&mut tasks[l_i], "UNBLOCKED".to_string());
      for dep in deps {
        for r_i in 0..tasks.len() {
          if tasks[r_i].uuid() == &dep {
            let l_status = tasks[l_i].status();
            let r_status = tasks[r_i].status();
            if l_status != &TaskStatus::Completed
              && l_status != &TaskStatus::Deleted
              && r_status != &TaskStatus::Completed
              && r_status != &TaskStatus::Deleted
            {
              remove_tag(&mut tasks[l_i], "UNBLOCKED");
              add_tag(&mut tasks[l_i], "BLOCKED".to_string());
              add_tag(&mut tasks[r_i], "BLOCKING".to_string());
            }
            break;
          }
        }
      }
    }

    // other virtual tags
    // TODO: support all virtual tags that taskwarrior supports
    for task in tasks.iter_mut() {
      match task.status() {
        TaskStatus::Waiting => add_tag(task, "WAITING".to_string()),
        TaskStatus::Completed => add_tag(task, "COMPLETED".to_string()),
        TaskStatus::Pending => add_tag(task, "PENDING".to_string()),
        TaskStatus::Deleted => add_tag(task, "DELETED".to_string()),
        TaskStatus::Recurring => (),
      }
      if task.start().is_some() {
        add_tag(task, "ACTIVE".to_string());
      }
      if task.scheduled().is_some() {
        add_tag(task, "SCHEDULED".to_string());
      }
      if task.parent().is_some() {
        add_tag(task, "INSTANCE".to_string());
      }
      if task.until().is_some() {
        add_tag(task, "UNTIL".to_string());
      }
      if task.annotations().is_some() {
        add_tag(task, "ANNOTATED".to_string());
      }
      let virtual_tags = self.task_report_table.virtual_tags.clone();
      if task.tags().is_some() && task.tags().unwrap().iter().any(|s| !virtual_tags.contains(s)) {
        add_tag(task, "TAGGED".to_string());
      }
      if !task.uda().is_empty() {
        add_tag(task, "UDA".to_string());
      }
      if task.mask().is_some() {
        add_tag(task, "TEMPLATE".to_string());
      }
      if task.project().is_some() {
        add_tag(task, "PROJECT".to_string());
      }
      if task.priority().is_some() {
        add_tag(task, "PRIORITY".to_string());
      }
      if task.recur().is_some() {
        add_tag(task, "RECURRING".to_string());
        let r = task.recur().unwrap();
      }
      if let Some(d) = task.due() {
        let status = task.status();
        // due today
        if status != &TaskStatus::Completed && status != &TaskStatus::Deleted {
          let now = Local::now();
          let reference = datetime::local_from_utc(d);
          let d = d.clone();
          if (reference - chrono::Duration::nanoseconds(1)).month() == now.month() {
            add_tag(task, "MONTH".to_string());
          }
          if (reference - chrono::Duration::nanoseconds(1)).month() % 4 == now.month() % 4 {
            add_tag(task, "QUARTER".to_string());
          }
          if reference.year() == now.year() {
            add_tag(task, "YEAR".to_string());
          }
          match get_date_state(&d, self.config.due) {
            DateState::EarlierToday | DateState::LaterToday => {
              add_tag(task, "DUE".to_string());
              add_tag(task, "TODAY".to_string());
              add_tag(task, "DUETODAY".to_string());
            }
            DateState::AfterToday => {
              add_tag(task, "DUE".to_string());
              if reference.date_naive() == (now + chrono::Duration::days(1)).date_naive() {
                add_tag(task, "TOMORROW".to_string());
              }
            }
            _ => (),
          }
        }
      }
      if let Some(d) = task.due() {
        let status = task.status();
        // overdue
        if status != &TaskStatus::Completed && status != &TaskStatus::Deleted && status != &TaskStatus::Recurring {
          let now = Local::now().naive_utc();
          let d = NaiveDateTime::new(d.date(), d.time());
          if d < now {
            add_tag(task, "OVERDUE".to_string());
          }
        }
      }
    }
  }

  pub fn toggle_mark(&mut self) {
    if self.tasks.get(self.current_selection).is_some() {
      let selected = self.current_selection;
      let task_id = self.tasks[selected].id().unwrap_or_default();
      let task_uuid = *self.tasks[selected].uuid();

      if !self.marked.insert(task_uuid) {
        self.marked.remove(&task_uuid);
      }
    }
  }

  pub fn toggle_mark_all(&mut self) {
    for task in &self.tasks {
      if !self.marked.insert(*task.uuid()) {
        self.marked.remove(task.uuid());
      }
    }
  }

  pub fn escape(s: &str) -> String {
    let mut es = String::with_capacity(s.len() + 2);
    es.push('"');
    for ch in s.chars() {
      match ch {
        '"' => {
          es.push('\\');
          es.push(ch);
        }
        _ => es.push(ch),
      }
    }
    es.push('"');
    es
  }

  pub async fn handle_input(&mut self, input: KeyCode) -> Result<()> {
    match self.mode {
      Mode::Tasks(_) => {
        if self.mode == Mode::Tasks(Action::Report) && self.project_control(input) {
          return Ok(());
        }
        if self.report == "myprojects" && self.project_unsorted_count > 0 && self.current_selection == self.tasks.len() {
          let allowed = [
            KeyCode::Esc,
            KeyCode::Down,
            KeyCode::Up,
            KeyCode::PageDown,
            KeyCode::PageUp,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::Ctrl('c'),
            self.keyconfig.quit,
            self.keyconfig.down,
            self.keyconfig.up,
            self.keyconfig.page_down,
            self.keyconfig.page_up,
            self.keyconfig.go_to_top,
            self.keyconfig.go_to_bottom,
            self.keyconfig.next_tab,
            self.keyconfig.previous_tab,
            self.keyconfig.help,
            self.keyconfig.refresh,
            self.keyconfig.sync_issue,
          ];
          if !allowed.contains(&input) {
            return Ok(());
          }
        }
        self.handle_input_by_task_mode(input).await?;
      }
      Mode::Projects => {
        self.open_report_tab(ReportTab::Projects).await?;
      }
      Mode::Timesheet => {
        if input == self.keyconfig.quit || input == KeyCode::Ctrl('c') {
          self.should_quit = true;
        } else if input == self.keyconfig.next_tab {
          self.mode = Mode::Calendar;
        } else if input == self.keyconfig.previous_tab {
          let previous = if self.triage_tab_enabled {
            ReportTab::Triage
          } else {
            ReportTab::Projects
          };
          self.open_report_tab(previous).await?;
        } else if input == KeyCode::Up || input == self.keyconfig.up {
          self.timesheet_scroll = self.timesheet_scroll.saturating_sub(1);
        } else if input == KeyCode::Down || input == self.keyconfig.down {
          self.timesheet_scroll = self.timesheet_scroll.saturating_add(1);
        } else if input == KeyCode::PageUp || input == self.keyconfig.page_up {
          self.timesheet_scroll = self.timesheet_scroll.saturating_sub(self.terminal_height);
        } else if input == KeyCode::PageDown || input == self.keyconfig.page_down {
          self.timesheet_scroll = self.timesheet_scroll.saturating_add(self.terminal_height);
        }
        // The tab bar and shortcut footer each occupy one row.
        let viewport = self.terminal_height.saturating_sub(2);
        let max_scroll = self.timesheet_line_count.saturating_sub(viewport);
        self.timesheet_scroll = self.timesheet_scroll.min(max_scroll);
      }
      Mode::Calendar => {
        if input == self.keyconfig.quit || input == KeyCode::Ctrl('c') {
          self.should_quit = true;
        } else if input == self.keyconfig.next_tab {
          if self.config.uda_change_focus_rotate {
            self.open_report_tab(ReportTab::Tasks).await?;
          }
        } else if input == self.keyconfig.previous_tab {
          self.mode = Mode::Timesheet;
        } else if input == KeyCode::Up || input == self.keyconfig.up {
          if self.calendar_year > 0 {
            self.calendar_year -= 1;
          }
        } else if input == KeyCode::Down || input == self.keyconfig.down {
          self.calendar_year += 1;
        } else if input == KeyCode::PageUp || input == self.keyconfig.page_up {
          self.task_report_previous_page();
        } else if input == KeyCode::PageDown || input == self.keyconfig.page_down {
          self.calendar_year += 10;
        } else if input == KeyCode::Ctrl('e') {
          self.task_details_scroll_down();
        } else if input == KeyCode::Ctrl('y') {
          self.task_details_scroll_up();
        } else if input == self.keyconfig.done {
          if self.config.uda_task_report_prompt_on_done {
            self.mode = Mode::Tasks(Action::DonePrompt);
            if self.task_current().is_none() {
              self.mode = Mode::Tasks(Action::Report);
            }
          } else {
            match self.task_done() {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
            if self.calendar_year > 0 {
              self.calendar_year -= 10;
            }
          }
        }
      }
    }
    self.update_task_table_state();
    Ok(())
  }

  // The Linear Triage view keeps only the keys that fit an issue nobody has
  // accepted yet. It owns accept, decline, assign and details; open, spawn and
  // later keep their usual shortcuts; the rest do nothing there.
  fn triage_key(&self, input: KeyCode) -> TriageKey {
    let keys = &self.keyconfig;
    if self.report != "triage" {
      TriageKey::Usual
    } else if input == keys.shortcut3 {
      TriageKey::Linear("accept")
    } else if input == keys.shortcut5 {
      TriageKey::Linear("decline")
    } else if input == keys.shortcut7 {
      TriageKey::Linear("assign")
    } else if input == keys.zoom || input == KeyCode::Char('Z') {
      TriageKey::Linear("details")
    } else if [
      keys.shortcut0,
      keys.shortcut2,
      keys.shortcut6,
      keys.shortcut8,
      keys.start_stop,
      keys.done,
      KeyCode::Char('b'),
    ]
    .contains(&input)
    {
      TriageKey::Inert
    } else {
      TriageKey::Usual
    }
  }

  async fn handle_input_by_task_mode(&mut self, input: KeyCode) -> Result<()> {
    if matches!(self.mode, Mode::Tasks(Action::Report)) {
      match self.triage_key(input) {
        TriageKey::Usual => {}
        TriageKey::Inert => return Ok(()),
        TriageKey::Linear(action) => {
          let result = self.linear_triage(action).await;
          self.update(true).await?;
          if let Err(error) = result {
            self.error = Some(error);
            self.mode = Mode::Tasks(Action::Error);
          }
          return Ok(());
        }
      }
    }
    if let Mode::Tasks(task_mode) = &self.mode {
      match task_mode {
        Action::Report => {
          if input == KeyCode::Char('S')
            && let Some(command) = self.handoff_navigation_command()
          {
            self.queue_write(TaskWrite::new("Handoff", true, Select::Nothing, (command, None)), &[]);
            // The default sync key shares S. Prefer the handoff action on handoff rows;
            // sync remains available there when configured to another key.
            if input == self.keyconfig.sync_issue {
              return Ok(());
            }
          }
          if input == KeyCode::Char('b')
            && let Some(command) = self.handoff_floater_toggle_command()
          {
            self.queue_write(TaskWrite::new("Brief", true, Select::Nothing, (command, None)), &[]);
          }
          if input == KeyCode::Tab
            && let Some(command) = self.brief_focus_command()
          {
            self.queue_write(TaskWrite::new("Brief", true, Select::Nothing, (command, None)), &[]);
          }
          if input == KeyCode::Esc {
            self.marked.clear();
            self.tab_marks_pending = None;
          } else if input == self.keyconfig.quit || input == KeyCode::Ctrl('c') {
            self.should_quit = true;
          } else if input == self.keyconfig.select {
            self.task_table_state.multiple_selection();
            self.toggle_mark();
          } else if input == self.keyconfig.select_all {
            self.task_table_state.multiple_selection();
            self.toggle_mark_all();
          } else if input == self.keyconfig.refresh {
            self.update(true).await?;
          } else if input == self.keyconfig.go_to_bottom || input == KeyCode::End {
            self.task_report_bottom();
          } else if input == self.keyconfig.go_to_top || input == KeyCode::Home {
            self.task_report_top();
          } else if input == KeyCode::Down || input == self.keyconfig.down {
            self.task_report_next();
          } else if input == KeyCode::Up || input == self.keyconfig.up {
            self.task_report_previous();
          } else if input == KeyCode::PageDown || input == self.keyconfig.page_down {
            self.task_report_next_page();
          } else if input == KeyCode::PageUp || input == self.keyconfig.page_up {
            self.task_report_previous_page();
          } else if input == KeyCode::Ctrl('e') {
            self.task_details_scroll_down();
          } else if input == KeyCode::Ctrl('y') {
            self.task_details_scroll_up();
          } else if input == self.keyconfig.done {
            if let Err(error) = self.actionable_task_uuids() {
              self.error = Some(error);
              self.mode = Mode::Tasks(Action::Error);
            } else if self.config.uda_task_report_prompt_on_done {
              self.mode = Mode::Tasks(Action::DonePrompt);
              if self.task_current().is_none() {
                self.mode = Mode::Tasks(Action::Report);
              }
            } else {
              match self.task_done() {
                Ok(_) => self.update(true).await?,
                Err(e) => {
                  self.error = Some(e);
                  self.mode = Mode::Tasks(Action::Error);
                }
              }
            }
          } else if input == self.keyconfig.delete {
            if let Err(error) = self.actionable_task_uuids() {
              self.error = Some(error);
              self.mode = Mode::Tasks(Action::Error);
            } else if self.config.uda_task_report_prompt_on_delete {
              self.mode = Mode::Tasks(Action::DeletePrompt);
              if self.task_current().is_none() {
                self.mode = Mode::Tasks(Action::Report);
              }
            } else {
              match self.task_delete() {
                Ok(_) => self.update(true).await?,
                Err(e) => {
                  self.error = Some(e);
                  self.mode = Mode::Tasks(Action::Error);
                }
              }
            }
          } else if input == self.keyconfig.start_stop {
            match self.task_start_stop_or_shortcut().await {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.quick_tag {
            match self.task_quick_tag() {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.edit {
            match self.task_edit().await {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.duplicate {
            match self.task_duplicate() {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.undo {
            if self.config.uda_task_report_prompt_on_undo {
              self.mode = Mode::Tasks(Action::UndoPrompt);
              if self.task_current().is_none() {
                self.mode = Mode::Tasks(Action::Report);
              }
            } else {
              match self.task_undo() {
                Ok(_) => self.update(true).await?,
                Err(e) => {
                  self.error = Some(e);
                  self.mode = Mode::Tasks(Action::Error);
                }
              }
            }
          } else if input == self.keyconfig.modify {
            self.mode = Mode::Tasks(Action::Modify);
            self.command_history.reset();
            self.history_status = Some(format!(
              "{} / {}",
              self
                .command_history
                .history_index()
                .unwrap_or_else(|| self.command_history.history_len().saturating_sub(1))
                .saturating_add(1),
              self.command_history.history_len()
            ));
            self.update_completion_list();
            match self.task_table_state.mode() {
              TableMode::SingleSelection => match self.task_current() {
                Some(t) => {
                  let mut s = format!("{} ", Self::escape(t.description()));
                  if self.config.uda_prefill_task_metadata {
                    if t.tags().is_some() {
                      let virtual_tags = self.task_report_table.virtual_tags.clone();
                      for tag in t.tags().unwrap() {
                        if !virtual_tags.contains(tag) {
                          s = format!("{}+{} ", s, tag);
                        }
                      }
                    }
                    if t.project().is_some() {
                      s = format!("{}project:{} ", s, t.project().unwrap());
                    }
                    if t.priority().is_some() {
                      s = format!("{}priority:{} ", s, t.priority().unwrap());
                    }
                    if t.due().is_some() {
                      let date = t.due().unwrap();
                      s = format!("{}due:{} ", s, get_formatted_datetime(date));
                    }
                  }
                  self.modify.update(&s, s.as_str().len(), &mut self.changes);
                }
                None => self.modify.update("", 0, &mut self.changes),
              },
              TableMode::MultipleSelection => self.modify.update("", 0, &mut self.changes),
            }
          } else if input == self.keyconfig.shell {
            self.mode = Mode::Tasks(Action::Subprocess);
          } else if input == self.keyconfig.log {
            self.mode = Mode::Tasks(Action::Log);
            self.command_history.reset();
            self.history_status = Some(format!(
              "{} / {}",
              self
                .command_history
                .history_index()
                .unwrap_or_else(|| self.command_history.history_len().saturating_sub(1))
                .saturating_add(1),
              self.command_history.history_len()
            ));
            self.update_completion_list();
          } else if input == self.keyconfig.add {
            self.mode = Mode::Tasks(Action::Add);
            self.command_history.reset();
            self.history_status = Some(format!(
              "{} / {}",
              self
                .command_history
                .history_index()
                .unwrap_or_else(|| self.command_history.history_len().saturating_sub(1))
                .saturating_add(1),
              self.command_history.history_len()
            ));
            self.update_completion_list();
          } else if input == self.keyconfig.annotate {
            self.mode = Mode::Tasks(Action::Annotate);
            self.command_history.reset();
            self.history_status = Some(format!(
              "{} / {}",
              self
                .command_history
                .history_index()
                .unwrap_or_else(|| self.command_history.history_len().saturating_sub(1))
                .saturating_add(1),
              self.command_history.history_len()
            ));
            self.update_completion_list();
          } else if input == self.keyconfig.help {
            self.mode = Mode::Tasks(Action::HelpPopup);
          } else if input == self.keyconfig.project_filter {
            if self.toggle_project_filter() {
              self.update(true).await?;
            }
          } else if input == self.keyconfig.sync_issue {
            match self.task_sync_issue() {
              Ok(()) => self.update(true).await?,
              Err(error) => {
                self.error = Some(error);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.gordon {
            if let Err(error) = self.task_send_gordon() {
              self.error = Some(error);
              self.mode = Mode::Tasks(Action::Error);
            }
          } else if input == self.keyconfig.answer {
            if let Err(error) = self.task_send_answer() {
              self.error = Some(error);
              self.mode = Mode::Tasks(Action::Error);
            }
          } else if input == self.keyconfig.filter {
            self.mode = Mode::Tasks(Action::Filter);
            self.filter_history.reset();
            self.history_status = Some(format!(
              "{} / {}",
              self
                .filter_history
                .history_index()
                .unwrap_or_else(|| self.filter_history.history_len().saturating_sub(1))
                .saturating_add(1),
              self.filter_history.history_len()
            ));
            self.update_completion_list();
          } else if input == KeyCode::Char(':') {
            self.mode = Mode::Tasks(Action::Jump);
          } else if input == self.keyconfig.shortcut1 {
            match self.task_shortcut(1).await {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.update(true).await?;
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.priority_h {
            match self.task_priority("H") {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.priority_m {
            match self.task_priority("M") {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.priority_l {
            match self.task_priority("L") {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.priority_n {
            match self.task_priority("") {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.shortcut2 {
            match self.task_shortcut(2).await {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.update(true).await?;
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.shortcut3 {
            match self.task_shortcut(3).await {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.update(true).await?;
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.shortcut4 {
            match self.task_shortcut(4).await {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.update(true).await?;
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.shortcut5 {
            match self.task_shortcut(5).await {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.update(true).await?;
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.shortcut6 {
            match self.task_shortcut(6).await {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.update(true).await?;
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.shortcut7 {
            match self.task_shortcut(7).await {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.update(true).await?;
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.shortcut8 {
            match self.task_shortcut(8).await {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.update(true).await?;
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.shortcut9 {
            match self.task_shortcut(9).await {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.update(true).await?;
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.shortcut0 {
            match self.task_shortcut(0).await {
              Ok(_) => self.update(true).await?,
              Err(e) => {
                self.update(true).await?;
                self.error = Some(e);
                self.mode = Mode::Tasks(Action::Error);
              }
            }
          } else if input == self.keyconfig.zoom {
            self.zoom_task_details().await;
          } else if input == self.keyconfig.transpose {
            self.toggle_task_info_location();
          } else if input == self.keyconfig.context_menu {
            self.contexts.search.clear();
            // Pre-select the active context.
            let active_pos = self
              .contexts
              .filtered_indices()
              .iter()
              .position(|&ri| self.contexts.rows[ri].active == "yes")
              .unwrap_or(0);
            self.contexts.table_state.select(Some(active_pos));
            self.mode = Mode::Tasks(Action::ContextMenu);
          } else if input == self.keyconfig.report_menu {
            let data = match Self::task_show_output(&self.task_exe) {
              Ok(data) => data,
              Err(error) => {
                self.error = Some(error.to_string());
                self.previous_mode = Some(self.mode.clone());
                self.mode = Mode::Tasks(Action::Error);
                return Ok(());
              }
            };
            self.reports.update_data(&self.report, &data);
            self.reports.search.clear();
            // Pre-select the active report.
            let active_pos = self
              .reports
              .filtered_indices()
              .iter()
              .position(|&ri| self.reports.rows[ri].active == "yes")
              .unwrap_or(0);
            self.reports.table_state.select(Some(active_pos));
            self.mode = Mode::Tasks(Action::ReportMenu);
          } else if input == self.keyconfig.previous_tab {
            match ReportTab::from_report(&self.report) {
              ReportTab::Triage => self.open_report_tab(ReportTab::Projects).await?,
              ReportTab::Projects => self.open_report_tab(ReportTab::Tasks).await?,
              ReportTab::Tasks if self.config.uda_change_focus_rotate => self.mode = Mode::Calendar,
              ReportTab::Tasks => {}
            }
          } else if input == self.keyconfig.next_tab {
            match ReportTab::from_report(&self.report) {
              ReportTab::Tasks => self.open_report_tab(ReportTab::Projects).await?,
              ReportTab::Projects if self.triage_tab_enabled => self.open_report_tab(ReportTab::Triage).await?,
              ReportTab::Projects | ReportTab::Triage => {
                self.mode = Mode::Timesheet;
                self.timesheet_dirty = true;
                self.update(false).await?;
              }
            }
          } else if input == KeyCode::Char('Z') && self.keyconfig.zoom == KeyCode::Char('z') {
            self.zoom_task_details().await;
          }
        }
        Action::ContextMenu => {
          match input {
            // Esc: clear search first; if already empty, close the menu.
            KeyCode::Esc => {
              if !self.contexts.search.is_empty() {
                let previous_row_index = self.context_selected_row_index();
                self.contexts.search.clear();
                self.restore_context_selection(previous_row_index);
                self.maybe_autoselect_context_menu().await?;
              } else {
                self.mode = Mode::Tasks(Action::Report);
              }
            }
            // Backspace removes the last search character.
            KeyCode::Backspace => {
              let previous_row_index = self.context_selected_row_index();
              self.contexts.search.pop();
              self.restore_context_selection(previous_row_index);
              self.maybe_autoselect_context_menu().await?;
            }
            KeyCode::Char('\n') => {
              if self.error.is_some() {
                self.previous_mode = Some(self.mode.clone());
                self.mode = Mode::Tasks(Action::Error);
              } else {
                match self.context_select() {
                  Ok(true) => {
                    self.update(true).await?;
                    if self.config.uda_context_menu_close_on_select {
                      self.mode = Mode::Tasks(Action::Report);
                    }
                  }
                  Ok(false) => {}
                  Err(e) => {
                    self.error = Some(e.to_string());
                    self.mode = Mode::Tasks(Action::Error);
                  }
                }
              }
            }
            // Printable characters feed the search bar (except quit when search is empty).
            KeyCode::Char(c) => {
              if self.contexts.search.is_empty() && input == self.keyconfig.quit {
                self.mode = Mode::Tasks(Action::Report);
              } else {
                let previous_row_index = self.context_selected_row_index();
                self.contexts.search.push(c);
                self.restore_context_selection(previous_row_index);
                self.maybe_autoselect_context_menu().await?;
              }
            }
            _ if input == KeyCode::Down || input == self.keyconfig.down => {
              self.context_next();
              self.maybe_autoselect_context_menu().await?;
            }
            _ if input == KeyCode::Up || input == self.keyconfig.up => {
              self.context_previous();
              self.maybe_autoselect_context_menu().await?;
            }
            _ => {}
          }
        }
        Action::ReportMenu => {
          match input {
            // Esc: clear search first; if already empty, close the menu.
            KeyCode::Esc => {
              if !self.reports.search.is_empty() {
                let previous_row_index = self.report_selected_row_index();
                self.reports.search.clear();
                self.restore_report_selection(previous_row_index);
                self.maybe_autoselect_report_menu().await?;
              } else {
                self.mode = Mode::Tasks(Action::Report);
              }
            }
            // Backspace removes the last search character.
            KeyCode::Backspace => {
              let previous_row_index = self.report_selected_row_index();
              self.reports.search.pop();
              self.restore_report_selection(previous_row_index);
              self.maybe_autoselect_report_menu().await?;
            }
            KeyCode::Char('\n') => {
              self.activate_report_menu_selection(false).await?;
            }
            KeyCode::Char(c @ '1'..='9') => {
              let index = (c as usize) - ('1' as usize);
              if index < self.reports.filtered_indices().len() {
                self.reports.table_state.select(Some(index));
                self.activate_report_menu_selection(true).await?;
              }
            }
            // Printable characters feed the search bar (except quit when search is empty).
            KeyCode::Char(c) => {
              if self.reports.search.is_empty() && input == self.keyconfig.quit {
                self.mode = Mode::Tasks(Action::Report);
              } else {
                let previous_row_index = self.report_selected_row_index();
                self.reports.search.push(c);
                self.restore_report_selection(previous_row_index);
                self.maybe_autoselect_report_menu().await?;
              }
            }
            _ if input == KeyCode::Down || input == self.keyconfig.down => {
              self.report_next();
              self.maybe_autoselect_report_menu().await?;
            }
            _ if input == KeyCode::Up || input == self.keyconfig.up => {
              self.report_previous();
              self.maybe_autoselect_report_menu().await?;
            }
            _ => {}
          }
        }
        Action::HelpPopup => {
          if input == self.keyconfig.quit || input == KeyCode::Esc {
            self.mode = Mode::Tasks(Action::Report);
          } else if input == self.keyconfig.down {
            self.help_popup.scroll = self.help_popup.scroll.checked_add(1).unwrap_or(0);
            let th = (self.help_popup.text_height as u16).saturating_sub(1);
            if self.help_popup.scroll > th {
              self.help_popup.scroll = th;
            }
          } else if input == self.keyconfig.up {
            self.help_popup.scroll = self.help_popup.scroll.saturating_sub(1);
          }
        }
        Action::Modify => match input {
          KeyCode::Esc => {
            if self.show_completion_pane {
              self.show_completion_pane = false;
              self.completion_list.unselect();
            } else {
              self.modify.update("", 0, &mut self.changes);
              self.mode = Mode::Tasks(Action::Report);
            }
          }
          KeyCode::Char('\n') => {
            if self.show_completion_pane {
              self.show_completion_pane = false;
              if let Some((_, (r, _, o, _, _))) = self.completion_list.selected() {
                Self::apply_completion_to_buffer(&mut self.modify, &r, &o, &mut self.changes);
              }
              self.completion_list.unselect();
            } else if self.error.is_some() {
              self.previous_mode = Some(self.mode.clone());
              self.mode = Mode::Tasks(Action::Error);
            } else {
              match self.task_modify() {
                Ok(_) => {
                  self.mode = Mode::Tasks(Action::Report);
                  self.command_history.add(self.modify.as_str());
                  self.modify.update("", 0, &mut self.changes);
                  self.update(true).await?;
                }
                Err(e) => {
                  self.error = Some(e);
                  self.mode = Mode::Tasks(Action::Error);
                }
              }
            }
          }
          KeyCode::Tab | KeyCode::Ctrl('n') => {
            if !self.completion_list.is_empty() {
              self.update_input_for_completion();
              let candidates = self.completion_list.candidates();
              if candidates.len() == 1 {
                let (r, _, o, _, _) = candidates.into_iter().next().unwrap();
                Self::apply_completion_to_buffer(&mut self.modify, &r, &o, &mut self.changes);
                self.show_completion_pane = false;
                self.completion_list.unselect();
                self.update_input_for_completion();
              } else {
                if !self.show_completion_pane {
                  self.show_completion_pane = true;
                }
                self.completion_list.next();
              }
            }
          }
          KeyCode::BackTab | KeyCode::Ctrl('p') => {
            if self.show_completion_pane && !self.completion_list.is_empty() {
              self.completion_list.previous();
            }
          }

          KeyCode::Up => {
            if self.show_completion_pane && !self.completion_list.is_empty() {
              self.completion_list.previous();
            } else if let Some(s) = self
              .command_history
              .history_search(&self.modify.as_str()[..self.modify.pos()], HistoryDirection::Reverse)
            {
              let p = self.modify.pos();
              self.modify.update("", 0, &mut self.changes);
              self.modify.update(&s, std::cmp::min(s.len(), p), &mut self.changes);
              self.history_status = Some(format!(
                "{} / {}",
                self
                  .command_history
                  .history_index()
                  .unwrap_or_else(|| self.command_history.history_len().saturating_sub(1))
                  .saturating_add(1),
                self.command_history.history_len()
              ));
            }
          }
          KeyCode::Down => {
            if self.show_completion_pane && !self.completion_list.is_empty() {
              self.completion_list.next();
            } else if let Some(s) = self
              .command_history
              .history_search(&self.modify.as_str()[..self.modify.pos()], HistoryDirection::Forward)
            {
              let p = self.modify.pos();
              self.modify.update("", 0, &mut self.changes);
              self.modify.update(&s, std::cmp::min(s.len(), p), &mut self.changes);
              self.history_status = Some(format!(
                "{} / {}",
                self
                  .command_history
                  .history_index()
                  .unwrap_or_else(|| self.command_history.history_len().saturating_sub(1))
                  .saturating_add(1),
                self.command_history.history_len()
              ));
            }
          }
          _ => {
            self.command_history.reset();
            handle_movement(&mut self.modify, input, &mut self.changes);
            self.update_input_for_completion();
          }
        },
        Action::Subprocess => match input {
          KeyCode::Char('\n') => {
            if self.error.is_some() {
              self.previous_mode = Some(self.mode.clone());
              self.mode = Mode::Tasks(Action::Error);
            } else {
              match self.task_subprocess() {
                Ok(_) => {
                  self.mode = Mode::Tasks(Action::Report);
                  self.reset_command();
                  self.update(true).await?;
                }
                Err(e) => {
                  self.error = Some(e);
                  self.mode = Mode::Tasks(Action::Error);
                }
              }
            }
          }
          KeyCode::Esc => {
            self.reset_command();
            self.mode = Mode::Tasks(Action::Report);
          }
          _ => handle_movement(&mut self.command, input, &mut self.changes),
        },
        Action::Log => match input {
          KeyCode::Esc => {
            if self.show_completion_pane {
              self.show_completion_pane = false;
              self.completion_list.unselect();
            } else {
              self.reset_command();
              self.history_status = None;
              self.mode = Mode::Tasks(Action::Report);
            }
          }
          KeyCode::Char('\n') => {
            if self.show_completion_pane {
              self.show_completion_pane = false;
              if let Some((_, (r, _, o, _, _))) = self.completion_list.selected() {
                Self::apply_completion_to_buffer(&mut self.command, &r, &o, &mut self.changes);
              }
              self.completion_list.unselect();
            } else if self.error.is_some() {
              self.previous_mode = Some(self.mode.clone());
              self.mode = Mode::Tasks(Action::Error);
            } else {
              match self.task_log() {
                Ok(_) => {
                  self.mode = Mode::Tasks(Action::Report);
                  self.command_history.add(self.command.as_str());
                  self.reset_command();
                  self.history_status = None;
                  self.update(true).await?;
                }
                Err(e) => {
                  self.error = Some(e);
                  self.mode = Mode::Tasks(Action::Error);
                }
              }
            }
          }
          KeyCode::Tab | KeyCode::Ctrl('n') => {
            if !self.completion_list.is_empty() {
              self.update_input_for_completion();
              let candidates = self.completion_list.candidates();
              if candidates.len() == 1 {
                let (r, _, o, _, _) = candidates.into_iter().next().unwrap();
                Self::apply_completion_to_buffer(&mut self.command, &r, &o, &mut self.changes);
                self.show_completion_pane = false;
                self.completion_list.unselect();
                self.update_input_for_completion();
              } else {
                if !self.show_completion_pane {
                  self.show_completion_pane = true;
                }
                self.completion_list.next();
              }
            }
          }
          KeyCode::BackTab | KeyCode::Ctrl('p') => {
            if self.show_completion_pane && !self.completion_list.is_empty() {
              self.completion_list.previous();
            }
          }

          KeyCode::Up => {
            if self.show_completion_pane && !self.completion_list.is_empty() {
              self.completion_list.previous();
            } else if let Some(s) = self
              .command_history
              .history_search(&self.command.as_str()[..self.command.pos()], HistoryDirection::Reverse)
            {
              let p = self.command.pos();
              self.command.update("", 0, &mut self.changes);
              self.command.update(&s, std::cmp::min(s.len(), p), &mut self.changes);
              self.history_status = Some(format!(
                "{} / {}",
                self
                  .command_history
                  .history_index()
                  .unwrap_or_else(|| self.command_history.history_len().saturating_sub(1))
                  .saturating_add(1),
                self.command_history.history_len()
              ));
            }
          }
          KeyCode::Down => {
            if self.show_completion_pane && !self.completion_list.is_empty() {
              self.completion_list.next();
            } else if let Some(s) = self
              .command_history
              .history_search(&self.command.as_str()[..self.command.pos()], HistoryDirection::Forward)
            {
              let p = self.command.pos();
              self.command.update("", 0, &mut self.changes);
              self.command.update(&s, std::cmp::min(s.len(), p), &mut self.changes);
              self.history_status = Some(format!(
                "{} / {}",
                self
                  .command_history
                  .history_index()
                  .unwrap_or_else(|| self.command_history.history_len().saturating_sub(1))
                  .saturating_add(1),
                self.command_history.history_len()
              ));
            }
          }
          _ => {
            self.command_history.reset();
            handle_movement(&mut self.command, input, &mut self.changes);
            self.update_input_for_completion();
          }
        },
        Action::Annotate => match input {
          KeyCode::Esc => {
            if self.show_completion_pane {
              self.show_completion_pane = false;
              self.completion_list.unselect();
            } else {
              self.reset_command();
              self.mode = Mode::Tasks(Action::Report);
              self.history_status = None;
            }
          }
          KeyCode::Char('\n') => {
            if self.show_completion_pane {
              self.show_completion_pane = false;
              if let Some((_, (r, _, o, _, _))) = self.completion_list.selected() {
                Self::apply_completion_to_buffer(&mut self.command, &r, &o, &mut self.changes);
              }
              self.completion_list.unselect();
            } else if self.error.is_some() {
              self.previous_mode = Some(self.mode.clone());
              self.mode = Mode::Tasks(Action::Error);
            } else {
              match self.task_annotate() {
                Ok(_) => {
                  self.mode = Mode::Tasks(Action::Report);
                  self.command_history.add(self.command.as_str());
                  self.reset_command();
                  self.history_status = None;
                  self.update(true).await?;
                }
                Err(e) => {
                  self.error = Some(e);
                  self.mode = Mode::Tasks(Action::Error);
                }
              }
            }
          }
          KeyCode::Tab | KeyCode::Ctrl('n') => {
            if !self.completion_list.is_empty() {
              self.update_input_for_completion();
              let candidates = self.completion_list.candidates();
              if candidates.len() == 1 {
                let (r, _, o, _, _) = candidates.into_iter().next().unwrap();
                Self::apply_completion_to_buffer(&mut self.command, &r, &o, &mut self.changes);
                self.show_completion_pane = false;
                self.completion_list.unselect();
                self.update_input_for_completion();
              } else {
                if !self.show_completion_pane {
                  self.show_completion_pane = true;
                }
                self.completion_list.next();
              }
            }
          }
          KeyCode::BackTab | KeyCode::Ctrl('p') => {
            if self.show_completion_pane && !self.completion_list.is_empty() {
              self.completion_list.previous();
            }
          }
          KeyCode::Up => {
            if self.show_completion_pane && !self.completion_list.is_empty() {
              self.completion_list.previous();
            } else if let Some(s) = self
              .command_history
              .history_search(&self.command.as_str()[..self.command.pos()], HistoryDirection::Reverse)
            {
              let p = self.command.pos();
              self.command.update("", 0, &mut self.changes);
              self.command.update(&s, std::cmp::min(s.len(), p), &mut self.changes);
              self.history_status = Some(format!(
                "{} / {}",
                self
                  .command_history
                  .history_index()
                  .unwrap_or_else(|| self.command_history.history_len().saturating_sub(1))
                  .saturating_add(1),
                self.command_history.history_len()
              ));
            }
          }
          KeyCode::Down => {
            if self.show_completion_pane && !self.completion_list.is_empty() {
              self.completion_list.next();
            } else if let Some(s) = self
              .command_history
              .history_search(&self.command.as_str()[..self.command.pos()], HistoryDirection::Forward)
            {
              let p = self.command.pos();
              self.command.update("", 0, &mut self.changes);
              self.command.update(&s, std::cmp::min(s.len(), p), &mut self.changes);
              self.history_status = Some(format!(
                "{} / {}",
                self
                  .command_history
                  .history_index()
                  .unwrap_or_else(|| self.command_history.history_len().saturating_sub(1))
                  .saturating_add(1),
                self.command_history.history_len()
              ));
            }
          }

          _ => {
            self.command_history.reset();
            handle_movement(&mut self.command, input, &mut self.changes);
            self.update_input_for_completion();
          }
        },
        Action::Jump => match input {
          KeyCode::Char('\n') => {
            if self.error.is_some() {
              self.previous_mode = Some(self.mode.clone());
              self.mode = Mode::Tasks(Action::Error);
            } else {
              match self.task_report_jump() {
                Ok(_) => {
                  self.mode = Mode::Tasks(Action::Report);
                  self.reset_command();
                  self.update(true).await?;
                }
                Err(e) => {
                  self.reset_command();
                  self.error = Some(e.to_string());
                  self.mode = Mode::Tasks(Action::Error);
                }
              }
            }
          }
          KeyCode::Esc => {
            self.reset_command();
            self.mode = Mode::Tasks(Action::Report);
          }
          _ => handle_movement(&mut self.command, input, &mut self.changes),
        },
        Action::Add => match input {
          KeyCode::Esc => {
            if self.show_completion_pane {
              self.show_completion_pane = false;
              self.completion_list.unselect();
            } else {
              self.reset_command();
              self.history_status = None;
              self.mode = Mode::Tasks(Action::Report);
            }
          }
          KeyCode::Char('\n') => {
            if self.show_completion_pane {
              self.show_completion_pane = false;
              if let Some((_, (r, _, o, _, _))) = self.completion_list.selected() {
                Self::apply_completion_to_buffer(&mut self.command, &r, &o, &mut self.changes);
              }
              self.completion_list.unselect();
            } else if self.error.is_some() {
              self.previous_mode = Some(self.mode.clone());
              self.mode = Mode::Tasks(Action::Error);
            } else {
              match self.task_add() {
                Ok(_) => {
                  self.mode = Mode::Tasks(Action::Report);
                  self.command_history.add(self.command.as_str());
                  self.reset_command();
                  self.history_status = None;
                  self.update(true).await?;
                }
                Err(e) => {
                  self.error = Some(e);
                  self.mode = Mode::Tasks(Action::Error);
                }
              }
            }
          }
          KeyCode::Tab | KeyCode::Ctrl('n') => {
            if !self.completion_list.is_empty() {
              self.update_input_for_completion();
              let candidates = self.completion_list.candidates();
              if candidates.len() == 1 {
                let (r, _, o, _, _) = candidates.into_iter().next().unwrap();
                Self::apply_completion_to_buffer(&mut self.command, &r, &o, &mut self.changes);
                self.show_completion_pane = false;
                self.completion_list.unselect();
                self.update_input_for_completion();
              } else {
                if !self.show_completion_pane {
                  self.show_completion_pane = true;
                }
                self.completion_list.next();
              }
            }
          }
          KeyCode::BackTab | KeyCode::Ctrl('p') => {
            if self.show_completion_pane && !self.completion_list.is_empty() {
              self.completion_list.previous();
            }
          }
          KeyCode::Up => {
            if self.show_completion_pane && !self.completion_list.is_empty() {
              self.completion_list.previous();
            } else if let Some(s) = self
              .command_history
              .history_search(&self.command.as_str()[..self.command.pos()], HistoryDirection::Reverse)
            {
              let p = self.command.pos();
              self.command.update("", 0, &mut self.changes);
              self.command.update(&s, std::cmp::min(s.len(), p), &mut self.changes);
              self.history_status = Some(format!(
                "{} / {}",
                self
                  .command_history
                  .history_index()
                  .unwrap_or_else(|| self.command_history.history_len().saturating_sub(1))
                  .saturating_add(1),
                self.command_history.history_len()
              ));
            }
          }

          KeyCode::Down => {
            if self.show_completion_pane && !self.completion_list.is_empty() {
              self.completion_list.next();
            } else if let Some(s) = self
              .command_history
              .history_search(&self.command.as_str()[..self.command.pos()], HistoryDirection::Forward)
            {
              let p = self.command.pos();
              self.command.update("", 0, &mut self.changes);
              self.command.update(&s, std::cmp::min(s.len(), p), &mut self.changes);
              self.history_status = Some(format!(
                "{} / {}",
                self
                  .command_history
                  .history_index()
                  .unwrap_or_else(|| self.command_history.history_len().saturating_sub(1))
                  .saturating_add(1),
                self.command_history.history_len()
              ));
            }
          }
          _ => {
            self.command_history.reset();
            handle_movement(&mut self.command, input, &mut self.changes);
            self.update_input_for_completion();
          }
        },
        Action::Filter => match input {
          KeyCode::Esc => {
            if self.show_completion_pane {
              self.show_completion_pane = false;
              self.completion_list.unselect();
            } else {
              self.mode = Mode::Tasks(Action::Report);
              self.filter_history.add(self.filter.as_str());
              if self.config.uda_reset_filter_on_esc {
                self.filter.update("", 0, &mut self.changes);
                for c in self.config.filter.chars() {
                  self.filter.insert(c, 1, &mut self.changes);
                }
                self.update_input_for_completion();
                self.dirty = true;
              }
              self.history_status = None;
              self.update(true).await?;
            }
          }
          KeyCode::Char('\n') => {
            if self.show_completion_pane {
              self.show_completion_pane = false;
              if let Some((_, (r, _, o, _, _))) = self.completion_list.selected() {
                Self::apply_completion_to_buffer(&mut self.filter, &r, &o, &mut self.changes);
              }
              self.completion_list.unselect();
              self.dirty = true;
            } else if self.error.is_some() {
              self.previous_mode = Some(self.mode.clone());
              self.mode = Mode::Tasks(Action::Error);
            } else {
              self.mode = Mode::Tasks(Action::Report);
              self.filter_history.add(self.filter.as_str());
              self.history_status = None;
              self.update(true).await?;
            }
          }
          KeyCode::Up => {
            if self.show_completion_pane && !self.completion_list.is_empty() {
              self.completion_list.previous();
            } else if let Some(s) = self
              .filter_history
              .history_search(&self.filter.as_str()[..self.filter.pos()], HistoryDirection::Reverse)
            {
              let p = self.filter.pos();
              self.filter.update("", 0, &mut self.changes);
              self.filter.update(&s, std::cmp::min(p, s.len()), &mut self.changes);
              self.history_status = Some(format!(
                "{} / {}",
                self
                  .filter_history
                  .history_index()
                  .unwrap_or_else(|| self.filter_history.history_len().saturating_sub(1))
                  .saturating_add(1),
                self.filter_history.history_len()
              ));
              self.dirty = true;
            }
          }
          KeyCode::Down => {
            if self.show_completion_pane && !self.completion_list.is_empty() {
              self.completion_list.next();
            } else if let Some(s) = self
              .filter_history
              .history_search(&self.filter.as_str()[..self.filter.pos()], HistoryDirection::Forward)
            {
              let p = self.filter.pos();
              self.filter.update("", 0, &mut self.changes);
              self.filter.update(&s, std::cmp::min(p, s.len()), &mut self.changes);
              self.history_status = Some(format!(
                "{} / {}",
                self
                  .filter_history
                  .history_index()
                  .unwrap_or_else(|| self.filter_history.history_len().saturating_sub(1))
                  .saturating_add(1),
                self.filter_history.history_len()
              ));
              self.dirty = true;
            }
          }
          KeyCode::Tab | KeyCode::Ctrl('n') => {
            if !self.completion_list.is_empty() {
              self.update_input_for_completion();
              let candidates = self.completion_list.candidates();
              if candidates.len() == 1 {
                let (r, _, o, _, _) = candidates.into_iter().next().unwrap();
                Self::apply_completion_to_buffer(&mut self.filter, &r, &o, &mut self.changes);
                self.show_completion_pane = false;
                self.completion_list.unselect();
                self.update_input_for_completion();
                self.dirty = true;
              } else {
                if !self.show_completion_pane {
                  self.show_completion_pane = true;
                }
                self.completion_list.next();
              }
            }
          }
          KeyCode::BackTab | KeyCode::Ctrl('p') => {
            if self.show_completion_pane && !self.completion_list.is_empty() {
              self.completion_list.previous();
            }
          }
          KeyCode::Ctrl('r') => {
            self.filter.update("", 0, &mut self.changes);
            for c in self.config.filter.chars() {
              self.filter.insert(c, 1, &mut self.changes);
            }
            self.history_status = None;
            self.update_input_for_completion();
            self.dirty = true;
          }
          _ => {
            handle_movement(&mut self.filter, input, &mut self.changes);
            self.update_input_for_completion();
            self.dirty = true;
          }
        },
        Action::DonePrompt => {
          if input == self.keyconfig.done || input == KeyCode::Char('\n') {
            if self.error.is_some() {
              self.previous_mode = Some(self.mode.clone());
              self.mode = Mode::Tasks(Action::Error);
            } else {
              match self.task_done() {
                Ok(_) => {
                  self.mode = Mode::Tasks(Action::Report);
                  self.update(true).await?;
                }
                Err(e) => {
                  self.error = Some(e);
                  self.mode = Mode::Tasks(Action::Error);
                }
              }
            }
          } else if input == self.keyconfig.quit || input == KeyCode::Esc {
            self.mode = Mode::Tasks(Action::Report);
          } else {
            handle_movement(&mut self.command, input, &mut self.changes);
          }
        }
        Action::DeletePrompt => {
          if input == self.keyconfig.delete || input == KeyCode::Char('\n') {
            if self.error.is_some() {
              self.previous_mode = Some(self.mode.clone());
              self.mode = Mode::Tasks(Action::Error);
            } else {
              match self.task_delete() {
                Ok(_) => {
                  self.mode = Mode::Tasks(Action::Report);
                  self.update(true).await?;
                }
                Err(e) => {
                  self.error = Some(e);
                  self.mode = Mode::Tasks(Action::Error);
                }
              }
            }
          } else if input == self.keyconfig.quit || input == KeyCode::Esc {
            self.mode = Mode::Tasks(Action::Report);
          } else {
            handle_movement(&mut self.command, input, &mut self.changes);
          }
        }
        Action::UndoPrompt => {
          if input == self.keyconfig.undo || input == KeyCode::Char('\n') {
            if self.error.is_some() {
              self.previous_mode = Some(self.mode.clone());
              self.mode = Mode::Tasks(Action::Error);
            } else {
              match self.task_undo() {
                Ok(_) => {
                  self.mode = Mode::Tasks(Action::Report);
                  self.update(true).await?;
                }
                Err(e) => {
                  self.error = Some(e);
                  self.mode = Mode::Tasks(Action::Error);
                }
              }
            }
          } else if input == self.keyconfig.quit || input == KeyCode::Esc {
            self.mode = Mode::Tasks(Action::Report);
          } else {
            handle_movement(&mut self.command, input, &mut self.changes);
          }
        }
        Action::Error => {
          // since filter live updates, don't reset error status
          // for other actions, resetting error to None is required otherwise user cannot
          // ever successfully execute mode.
          if self.previous_mode != Some(Mode::Tasks(Action::Filter)) {
            self.error = None;
          }
          self.mode = self.previous_mode.clone().unwrap_or(Mode::Tasks(Action::Report));
          self.previous_mode = None;
        }
      }
    }
    self.update_task_table_state();
    Ok(())
  }

  pub fn update_completion_list(&mut self) {
    self.completion_list.clear();

    let tasks = if self.config.uda_task_report_use_all_tasks_for_completion {
      &self.all_tasks
    } else {
      &self.tasks
    };

    if let Mode::Tasks(Action::Modify | Action::Filter | Action::Annotate | Action::Add | Action::Log) = self.mode {
      for s in [
        "project:".to_string(),
        "priority:".to_string(),
        "due:".to_string(),
        "repo:".to_string(),
        "scheduled:".to_string(),
        "wait:".to_string(),
        "depends:".to_string(),
        "tag:".to_string(),
        "recur:".to_string(),
      ] {
        self.completion_list.insert(("attribute".to_string(), s));
      }
    }

    if let Mode::Tasks(Action::Modify | Action::Filter | Action::Annotate | Action::Add | Action::Log) = self.mode {
      for s in [
        ".before:",
        ".under:",
        ".below:",
        ".after:",
        ".over:",
        ".above:",
        ".by:",
        ".none:",
        ".any:",
        ".is:",
        ".equals:",
        ".isnt:",
        ".not:",
        ".has:",
        ".contains:",
        ".hasnt:",
        ".startswith:",
        ".left:",
        ".endswith:",
        ".right:",
        ".word:",
        ".noword:",
      ] {
        self.completion_list.insert(("modifier".to_string(), s.to_string()));
      }
    }

    if let Mode::Tasks(Action::Modify | Action::Filter | Action::Annotate | Action::Add | Action::Log) = self.mode {
      for priority in &self.config.uda_priority_values {
        let p = priority.to_string();
        self.completion_list.insert(("priority".to_string(), p));
      }
      let virtual_tags = self.task_report_table.virtual_tags.clone();
      for task in tasks {
        if let Some(tags) = task.tags() {
          for tag in tags {
            if !virtual_tags.contains(tag) {
              self.completion_list.insert(("tag".to_string(), tag.to_string()));
            }
          }
        }
      }
      for task in tasks {
        if let Some(tags) = task.tags() {
          for tag in tags {
            if !virtual_tags.contains(tag) {
              self.completion_list.insert(("+".to_string(), format!("+{}", tag)));
            }
          }
        }
      }
      for task in tasks {
        if let Some(project) = task.project() {
          let p = if project.contains(' ') {
            format!(r#""{}""#, project)
          } else {
            project.to_string()
          };
          self.completion_list.insert(("project".to_string(), p));
        }
      }
      for task in tasks {
        if let Some(date) = task.due() {
          self.completion_list.insert(("due".to_string(), get_formatted_datetime(date)));
        }
      }
      for task in tasks {
        if let Some(date) = task.wait() {
          self.completion_list.insert(("wait".to_string(), get_formatted_datetime(date)));
        }
      }
      for task in tasks {
        if let Some(date) = task.scheduled() {
          self.completion_list.insert(("scheduled".to_string(), get_formatted_datetime(date)));
        }
      }
      for task in tasks {
        if let Some(date) = task.end() {
          self.completion_list.insert(("end".to_string(), get_formatted_datetime(date)));
        }
      }
      // Add repo autocomplete from /home/decoder/loft directory
      if let Ok(entries) = fs::read_dir("/home/decoder/loft") {
        for entry in entries.flatten() {
          if let Ok(metadata) = entry.metadata()
            && metadata.is_dir()
            && let Some(dir_name) = entry.file_name().to_str()
          {
            // Skip hidden directories
            if !dir_name.starts_with('.') {
              let r = if dir_name.contains(' ') {
                format!(r#""{}""#, dir_name)
              } else {
                dir_name.to_string()
              };
              self.completion_list.insert(("repo".to_string(), r));
            }
          }
        }
      }
    }

    if self.mode == Mode::Tasks(Action::Filter) {
      self.completion_list.insert(("status".to_string(), "pending".into()));
      self.completion_list.insert(("status".to_string(), "completed".into()));
      self.completion_list.insert(("status".to_string(), "deleted".into()));
      self.completion_list.insert(("status".to_string(), "recurring".into()));
    }
  }

  pub fn update_input_for_completion(&mut self) {
    match self.mode {
      Mode::Tasks(Action::Add | Action::Annotate | Action::Log) => {
        let i = get_start_word_under_cursor(self.command.as_str(), self.command.pos());
        let input = self.command.as_str()[i..self.command.pos()].to_string();
        self.completion_list.input(input, "".to_string());
      }
      Mode::Tasks(Action::Modify) => {
        let i = get_start_word_under_cursor(self.modify.as_str(), self.modify.pos());
        let input = self.modify.as_str()[i..self.modify.pos()].to_string();
        self.completion_list.input(input, "".to_string());
      }
      Mode::Tasks(Action::Filter) => {
        let i = get_start_word_under_cursor(self.filter.as_str(), self.filter.pos());
        let input = self.filter.as_str()[i..self.filter.pos()].to_string();
        self.completion_list.input(input, "".to_string());
      }
      _ => {}
    }
  }

  /// Apply a completion candidate to the given line buffer.
  /// `replacement` is the full candidate string, `original` is the already-typed prefix.
  fn apply_completion_to_buffer(buffer: &mut LineBuffer, replacement: &str, original: &str, changes: &mut utils::Changeset) {
    let (before, after) = buffer.as_str().split_at(buffer.pos());
    let fs = format!("{}{}{}", before.trim_end_matches(original), replacement, after);
    buffer.update(&fs, buffer.pos() + replacement.len() - original.len(), changes);
  }
}

pub fn handle_movement(linebuffer: &mut LineBuffer, input: KeyCode, changes: &mut utils::Changeset) {
  match input {
    KeyCode::Ctrl('f') | KeyCode::Right => {
      linebuffer.move_forward(1);
    }
    KeyCode::Ctrl('b') | KeyCode::Left => {
      linebuffer.move_backward(1);
    }
    KeyCode::Backspace => {
      linebuffer.backspace(1, changes);
    }
    KeyCode::Ctrl('d') | KeyCode::Delete => {
      linebuffer.delete(1, changes);
    }
    KeyCode::Ctrl('a') | KeyCode::Home => {
      linebuffer.move_home();
    }
    KeyCode::Ctrl('e') | KeyCode::End => {
      linebuffer.move_end();
    }
    KeyCode::Alt('k') => {
      linebuffer.kill_line(changes);
    }
    KeyCode::Ctrl('u') => {
      linebuffer.discard_line(changes);
    }
    KeyCode::Ctrl('w') | KeyCode::AltBackspace | KeyCode::CtrlBackspace => {
      linebuffer.delete_prev_word(Word::Emacs, 1, changes);
    }
    KeyCode::Alt('d') | KeyCode::AltDelete | KeyCode::CtrlDelete => {
      linebuffer.delete_word(At::AfterEnd, Word::Emacs, 1, changes);
    }
    KeyCode::Alt('f') => {
      linebuffer.move_to_next_word(At::AfterEnd, Word::Emacs, 1);
    }
    KeyCode::Alt('b') => {
      linebuffer.move_to_prev_word(Word::Emacs, 1);
    }
    KeyCode::Alt('t') => {
      linebuffer.transpose_words(1, changes);
    }
    KeyCode::Char(c) => {
      linebuffer.insert(c, 1, changes);
    }
    _ => {}
  }
}

pub fn add_tag(task: &mut Task, tag: String) {
  match task.tags_mut() {
    Some(t) => t.push(tag),
    None => task.set_tags(Some(vec![tag])),
  }
}

pub fn remove_tag(task: &mut Task, tag: &str) {
  if let Some(t) = task.tags_mut()
    && let Some(index) = t.iter().position(|x| *x == tag)
  {
    t.remove(index);
  }
}

#[cfg(test)]
// Disabled, as "'" should be a String for more readable shlex shell escaping.
#[allow(clippy::single_char_pattern)]
mod tests {
  #[test]
  fn alt_k_kills_to_end_of_line() {
    let mut line = super::LineBuffer::with_capacity(32);
    let mut changes = super::utils::Changeset::default();
    for c in "hello world".chars() {
      super::handle_movement(&mut line, super::KeyCode::Char(c), &mut changes);
    }
    super::handle_movement(&mut line, super::KeyCode::Home, &mut changes);
    for _ in 0..6 {
      super::handle_movement(&mut line, super::KeyCode::Right, &mut changes);
    }
    super::handle_movement(&mut line, super::KeyCode::Alt('k'), &mut changes);
    assert_eq!(line.as_str(), "hello ");
  }
  use std::{
    ffi::OsStr,
    fmt::Write,
    fs::File,
    io,
    path::{Path, PathBuf},
  };

  use ratatui::{backend::TestBackend, buffer::Buffer};

  use super::*;

  fn get_taskdata_path() -> PathBuf {
    let taskdata_env_var = std::env::var("TASKDATA").expect("TASKDATA environment variable not set.");
    let taskdata_path = Path::new(&taskdata_env_var).to_owned();

    taskdata_path
  }

  fn task_exe() -> String {
    std::env::var("TASKWARRIOR_TUI_TASKWARRIOR_CLI").unwrap_or_else(|_| "task".to_string())
  }

  fn assert_task_has_tags(task: &Task, expected_tags: &[&str]) {
    let task_tags = task
      .tags()
      .unwrap_or_else(|| panic!("task {} should have tags", task.id().unwrap_or_default()));

    for expected_tag in expected_tags {
      assert!(
        task_tags.contains(&expected_tag.to_string()),
        "expected tag `{expected_tag}` in {:?}",
        task_tags
      );
    }
  }

  /// Returns a string representation of the given buffer for debugging purpose.
  fn buffer_view(buffer: &Buffer) -> String {
    let mut view = String::with_capacity(buffer.content.len() + buffer.area.height as usize * 3);
    for cells in buffer.content.chunks(buffer.area.width as usize) {
      let mut overwritten = vec![];
      let mut skip: usize = 0;
      view.push('"');
      for (x, c) in cells.iter().enumerate() {
        if skip == 0 {
          view.push_str(c.symbol());
        } else {
          overwritten.push((x, c.symbol()))
        }
        skip = std::cmp::max(skip, c.symbol().width()).saturating_sub(1);
      }
      view.push('"');
      if !overwritten.is_empty() {
        write!(&mut view, " Hidden by multi-width symbols: {:?}", overwritten).unwrap();
      }
      view.push('\n');
    }
    view
  }

  #[test]
  fn test_filter_sort_tokens() {
    for (token, expected) in [
      ("created", "entry-"),
      ("date", "entry-"),
      ("entry", "entry-"),
      ("oldest", "entry+"),
      ("due+,priority-", "due+,priority-"),
    ] {
      assert_eq!(filter_sort(&format!("+piotr sort:{token}")), ("+piotr".into(), Some(expected.into())));
    }
    assert_eq!(filter_sort("+piotr"), ("+piotr".into(), None));
    assert_eq!(
      filter_sort(r#"description:"sort:created meeting" sort:"#),
      (r#"description:"sort:created meeting" sort:"#.into(), None)
    );
    assert_eq!(filter_sort("sort:date +piotr sort:oldest"), ("+piotr".into(), Some("entry+".into())));
  }

  #[test]
  fn test_export_command_sort_override() {
    let mut command = std::process::Command::new("task");
    add_report_filter(&mut command, "next", "+piotr sort:created");
    command.arg("export").arg("next");
    let args: Vec<_> = command.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
    assert!(args.contains(&"rc.report.next.filter=+piotr".to_string()), "{args:?}");
    assert!(args.contains(&"rc.report.next.sort=entry-".to_string()), "{args:?}");
    println!("export command: {command:?}");
  }

  #[test]
  fn test_project_filter_sort_override() {
    let mut command = std::process::Command::new("task");
    add_report_filter(&mut command, "myprojects", "( +view sort:due+,priority- ) or ( status:pending +piotr )");
    let args: Vec<_> = command.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
    assert!(
      args.contains(&"rc.report.myprojects.filter=( +view  ) or ( status:pending +piotr )".to_string()),
      "{args:?}"
    );
    assert!(args.contains(&"rc.report.myprojects.sort=due+,priority-".to_string()), "{args:?}");
  }

  #[test]
  fn test_centered_rect() {
    assert_eq!(centered_rect(50, 50, Rect::new(0, 0, 100, 100)), Rect::new(25, 25, 50, 50));
  }

  // The least `task show` output Config::new accepts, plus extra lines.
  fn width_test_config(extra: &[&str]) -> Config {
    let mut data = vec![
      "data.location /tmp/taskwarrior-tui-tests",
      "rule.precedence.color keyword.,tag.,project.",
      "uda.priority.values H,M,L,",
      "report.next.filter status:pending",
    ];
    data.extend_from_slice(extra);
    Config::new(&data.join("\n"), "next").unwrap()
  }

  #[test]
  fn test_calculate_widths_caps_a_column_and_gives_a_relabeled_description_the_room() {
    let config = width_test_config(&["uda.taskwarrior-tui.task-report.column-max-width.project 8"]);
    let headers = ["ID", "Proj", "Desc"].map(String::from);
    let columns = ["id", "project.parent", "description.desc"].map(String::from);
    let tasks = vec![vec!["1".to_string(), "cloud-infrastructure-maintenance".to_string(), "short".to_string()]];

    let widths = TaskwarriorTui::calculate_widths(&config, &tasks, &headers, &columns, 60);

    // ID gains the selection indicator, the project stops at its cap and the
    // description fills the rest of the 60 cells less one separator per column.
    assert_eq!(widths, vec![4, 8, 44]);
  }

  #[test]
  fn projects_linear_width_keeps_issue_and_status() {
    let config = width_test_config(&[
      "uda.taskwarrior-tui.task-report.column-max-width.linear_issue_id 8",
      "uda.taskwarrior-tui.task-report.column-max-width.linear_status 5",
    ]);
    let headers = ["ID", "Action / current update", "Lin", "Status"].map(String::from);
    let columns = ["id", "description", "linear_issue_id", "linear_status"].map(String::from);
    let tasks = vec![vec![
      "1".into(),
      "A long action".into(),
      "DEVOPS-1688".into(),
      "Waiting for Review".into(),
    ]];
    let widths = TaskwarriorTui::calculate_widths(&config, &tasks, &headers, &columns, 60);
    assert!(widths[2] >= tasks[0][2].width());
    assert!(widths[3] >= tasks[0][3].width());
  }

  #[test]
  fn test_normalize_modify_attributes() {
    let mut args: Vec<String> = [
      "Kind:codex",
      "Due:tomorrow",
      "plain",
      "Note:",
      "x",
      "Unknown:value",
      "Kind:",
      "text Kind:claude",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    TaskwarriorTui::normalize_modify_attributes(&mut args, "kind\ndue\n");
    assert_eq!(
      args,
      [
        "kind:codex",
        "due:tomorrow",
        "plain",
        "Note:",
        "x",
        "Unknown:value",
        "kind:",
        "text Kind:claude"
      ]
    );
  }

  #[test]
  fn test_calculate_widths_without_columns_matches_the_definition_label() {
    let config = width_test_config(&[]);
    let headers = ["Name", "Definition", "Active"].map(String::from);
    let tasks = vec![vec!["work".to_string(), "+work".to_string(), "yes".to_string()]];

    let widths = TaskwarriorTui::calculate_widths(&config, &tasks, &headers, &[], 40);

    assert_eq!(widths, vec![6, 24, 6]);
  }

  #[test]
  fn test_calculate_widths_gives_a_title_column_the_room() {
    let config = width_test_config(&["uda.taskwarrior-tui.task-report.column-max-width.linear_requester 16"]);
    let headers = ["ID", "Linear", "From", "Title"].map(String::from);
    let columns = ["id", "linear_issue_id", "linear_requester", "linear_title"].map(String::from);
    let tasks = vec![vec!["1".into(), "ENGAI-1".into(), "Robin Afflerbach".into(), "short".into()]];

    let widths = TaskwarriorTui::calculate_widths(&config, &tasks, &headers, &columns, 60);

    // The title takes what the other columns leave, not its own short width.
    assert_eq!(widths[..3], [4, 7, 16]);
    assert_eq!(widths.iter().sum::<usize>(), 60 - 4 - 1);
  }

  #[tokio::test]
  async fn test_task_info_location_auto_and_override() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.config.uda_task_report_info_location = TaskInfoLocation::Auto;

    assert_eq!(app.task_info_location(TaskInfoLocation::AUTO_WIDTH_THRESHOLD), TaskInfoLocation::Bottom);
    assert_eq!(
      app.task_info_location(TaskInfoLocation::AUTO_WIDTH_THRESHOLD + 1),
      TaskInfoLocation::Right
    );

    app.terminal_width = TaskInfoLocation::AUTO_WIDTH_THRESHOLD;
    app.toggle_task_info_location();
    assert_eq!(app.task_info_location_override, Some(TaskInfoLocation::Right));
    assert_eq!(app.task_info_location_override_width, Some(TaskInfoLocation::AUTO_WIDTH_THRESHOLD));
    assert_eq!(app.task_info_location(TaskInfoLocation::AUTO_WIDTH_THRESHOLD), TaskInfoLocation::Right);

    assert_eq!(
      app.task_info_location(TaskInfoLocation::AUTO_WIDTH_THRESHOLD + 1),
      TaskInfoLocation::Right
    );
    assert_eq!(app.task_info_location_override, None);
    assert_eq!(app.task_info_location_override_width, None);
    assert_eq!(
      app.task_info_location(TaskInfoLocation::AUTO_WIDTH_THRESHOLD + 1),
      TaskInfoLocation::Right
    );
  }

  #[tokio::test]
  async fn test_task_info_location_fixed_toggle_returns_to_configured_value() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.config.uda_task_report_info_location = TaskInfoLocation::Bottom;
    app.terminal_width = TaskInfoLocation::AUTO_WIDTH_THRESHOLD + 1;

    app.toggle_task_info_location();
    assert_eq!(app.task_info_location_override, Some(TaskInfoLocation::Right));
    assert_eq!(app.task_info_location_override_width, None);
    assert_eq!(
      app.task_info_location(TaskInfoLocation::AUTO_WIDTH_THRESHOLD + 1),
      TaskInfoLocation::Right
    );

    app.toggle_task_info_location();
    assert_eq!(app.task_info_location_override, None);
    assert_eq!(app.task_info_location_override_width, None);
    assert_eq!(
      app.task_info_location(TaskInfoLocation::AUTO_WIDTH_THRESHOLD + 1),
      TaskInfoLocation::Bottom
    );
  }

  fn setup() {
    use std::process::Stdio;
    let mut f = File::open(get_taskdata_path().parent().unwrap().join("export.json")).unwrap();
    let mut s = String::new();
    f.read_to_string(&mut s).unwrap();
    let tasks = task_hookrs::import::import(s.as_bytes()).unwrap();
    // tasks.iter_mut().find(| t | t.id().unwrap() == 1).unwrap().priority_mut().replace(&mut "H".to_string());
    // tasks.iter_mut().find(| t | t.id().unwrap() == 2).unwrap().priority_mut().replace(&mut "H".to_string());
    // tasks.iter_mut().find(| t | t.id().unwrap() == 4).unwrap().tags_mut().replace(&mut vec!["test".to_string(), "another tag".to_string()]);
    assert!(task_hookrs::tw::save(&tasks).is_ok());
  }

  fn teardown() {
    let cd = get_taskdata_path();
    if cd.exists() {
      std::fs::remove_dir_all(cd).unwrap();
    }
  }

  fn reset_test_taskdata() {
    teardown();
    std::process::Command::new(task_exe()).arg("context").arg("none").output().unwrap();
  }

  fn reset_test_context() {
    std::process::Command::new(task_exe()).arg("context").arg("none").output().unwrap();
  }

  fn configure_context_menu_selection(app: &mut TaskwarriorTui, select_on_move: bool, close_on_select: bool) {
    app.config.uda_context_menu_select_on_move = select_on_move;
    app.config.uda_context_menu_close_on_select = close_on_select;
  }

  fn enable_context_menu_move_selection(app: &mut TaskwarriorTui) {
    configure_context_menu_selection(app, true, true);
  }

  fn configure_report_menu_selection(app: &mut TaskwarriorTui, select_on_move: bool, close_on_select: bool) {
    app.config.uda_report_menu_select_on_move = select_on_move;
    app.config.uda_report_menu_close_on_select = close_on_select;
  }

  fn enable_report_menu_move_selection(app: &mut TaskwarriorTui) {
    configure_report_menu_selection(app, true, true);
  }

  fn selected_context_filter(app: &TaskwarriorTui) -> Option<String> {
    let fi = app.contexts.table_state.current_selection()?;
    let ri = *app.contexts.filtered_indices().get(fi)?;
    Some(app.contexts.rows.get(ri)?.definition.clone())
  }

  fn selected_report_name(app: &TaskwarriorTui) -> Option<String> {
    let fi = app.reports.table_state.current_selection()?;
    let ri = *app.reports.filtered_indices().get(fi)?;
    Some(app.reports.rows.get(ri)?.name.clone())
  }

  async fn test_taskwarrior_tui_history() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    // setup();
    app.mode = Mode::Tasks(Action::Add);
    app.update_completion_list();
    let input = "Wash car";
    for c in input.chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }
    app.handle_input(KeyCode::Right).await.unwrap();
    let input = " +test";
    for c in input.chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }
    app.handle_input(KeyCode::Char('\n')).await.unwrap();

    app.mode = Mode::Tasks(Action::Add);

    app.update_completion_list();

    let backend = TestBackend::new(50, 15);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
      .draw(|f| {
        app.draw(f);
        app.draw(f);
      })
      .unwrap();

    let input = "Buy groceries";
    for c in input.chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }
    app.handle_input(KeyCode::Right).await.unwrap();
    let input = " +test";
    for c in input.chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }
    app.update(true).await.unwrap();
    app.handle_input(KeyCode::Down).await.unwrap();

    assert_eq!("\"Buy groceries\" +test", app.command.as_str());

    app.handle_input(KeyCode::Char('\n')).await.unwrap();

    app.mode = Mode::Tasks(Action::Add);
    app.update_completion_list();

    let backend = TestBackend::new(50, 15);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
      .draw(|f| {
        app.draw(f);
        app.draw(f);
      })
      .unwrap();

    let input = "Buy groceries";
    for c in input.chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }
    app.handle_input(KeyCode::Right).await.unwrap();
    app.handle_input(KeyCode::Backspace).await.unwrap();
    app.update(true).await.unwrap();
    app.handle_input(KeyCode::Down).await.unwrap();

    assert_eq!("\"Buy groceries", app.command.as_str());

    app.update(true).await.unwrap();

    app.handle_input(KeyCode::Up).await.unwrap();

    assert_eq!("\"Buy groceries\" +test", app.command.as_str());
    // teardown();
  }

  async fn test_multiline_paste_in_add_prompt_does_not_submit() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.mode = Mode::Tasks(Action::Add);
    app.update_completion_list();

    app.handle_paste("hello \n world");

    assert_eq!(Mode::Tasks(Action::Add), app.mode);
    assert_eq!("hello \n world", app.command.as_str());
  }

  async fn test_draw_command_shows_control_characters() {
    let app = TaskwarriorTui::new("next", false).await.unwrap();

    let backend = TestBackend::new(20, 3);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
      .draw(|f| {
        app.draw_command(
          f,
          f.area(),
          "hello \n world",
          (Span::styled("Add Task", Style::default().add_modifier(Modifier::BOLD)), None),
          utils::display_width("hello \n world"),
          false,
          None,
          None,
        );
      })
      .unwrap();

    assert!(buffer_view(terminal.backend().buffer()).contains("\"hello ^J world      \""));
  }

  #[tokio::test]
  async fn test_taskwarrior_tui() {
    reset_test_taskdata();

    let app = TaskwarriorTui::new("next", false).await.unwrap();

    assert!(
      app.task_by_index(0).is_none(),
      "Expected task data to be empty but found {} tasks. Delete contents of {:?} and {:?} and run the tests again.",
      app.tasks.len(),
      get_taskdata_path(),
      get_taskdata_path().parent().unwrap().join(".config")
    );

    let app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(
      app
        .task_by_uuid(Uuid::parse_str("3f43831b-88dc-45e2-bf0d-4aea6db634cc").unwrap())
        .is_none()
    );

    test_draw_empty_task_report().await;

    test_draw_calendar().await;
    test_draw_help_popup().await;

    setup();

    test_report_legend_and_pane_fit().await;
    test_handoff_columns_and_selection_gutter().await;
    test_shortcut_footer_all_views().await;
    test_selected_project_filter_toggle().await;

    let app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.task_by_index(0).is_some());

    let app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(
      app
        .task_by_uuid(Uuid::parse_str("3f43831b-88dc-45e2-bf0d-4aea6db634cc").unwrap())
        .is_some()
    );

    test_draw_task_report_with_extended_modify_command().await;
    test_draw_timesheet_styles_week_headers_with_actions().await;
    test_update_timesheet_uses_current_week_events().await;
    // test_draw_task_report();
    test_task_tags().await;
    test_task_style().await;
    test_task_style_keyword_color().await;
    test_task_style_uda_color_with_spaces_in_value().await;
    test_task_report_alternate_style().await;
    test_context_menu_enter_closes_menu().await;
    test_context_menu_enter_can_stay_open().await;
    test_context_menu_enter_with_no_matches_does_not_select().await;
    test_context_menu_selection_config_combinations_select_filtered_match_on_enter().await;
    test_context_menu_selection_config_combinations_keep_menu_open_with_no_matches().await;
    test_context_menu_selection_config_combinations_preserve_selection_while_filtering().await;
    test_context_menu_selection_config_combinations_move_to_top_when_selection_is_filtered_out().await;
    test_context_menu_enter_selects_filtered_match_when_select_on_move_is_enabled().await;
    test_context_menu_type_to_filter_selects_top_match_when_select_on_move_is_enabled().await;
    test_context_menu_backspace_selects_top_match_and_stays_open_when_select_on_move_is_enabled().await;
    test_context_menu_escape_clears_search_selects_top_match_and_stays_open_when_select_on_move_is_enabled().await;
    test_context_menu_enter_with_no_matches_stays_open_when_select_on_move_is_enabled().await;
    test_report_menu_enter_closes_menu().await;
    test_report_menu_digits_select_numbered_filtered_rows().await;
    test_report_menu_enter_can_stay_open().await;
    test_report_menu_enter_with_no_matches_does_not_select().await;
    test_report_menu_selection_config_combinations_select_filtered_match_on_enter().await;
    test_report_menu_selection_config_combinations_keep_menu_open_with_no_matches().await;
    test_report_menu_selection_config_combinations_preserve_selection_while_filtering().await;
    test_report_menu_selection_config_combinations_move_to_top_when_selection_is_filtered_out().await;
    test_report_menu_enter_selects_filtered_match_when_select_on_move_is_enabled().await;
    test_report_menu_type_to_filter_selects_top_match_when_select_on_move_is_enabled().await;
    test_report_menu_backspace_selects_top_match_and_stays_open_when_select_on_move_is_enabled().await;
    test_report_menu_escape_clears_search_selects_top_match_and_stays_open_when_select_on_move_is_enabled().await;
    test_report_menu_enter_with_no_matches_stays_open_when_select_on_move_is_enabled().await;
    test_task_context().await;
    test_task_tomorrow().await;
    test_task_earlier_today().await;
    test_task_later_today().await;
    test_task_details_are_cached_for_selected_task().await;
    test_taskwarrior_tui_history().await;
    test_multiline_paste_in_add_prompt_does_not_submit().await;
    test_draw_command_shows_control_characters().await;
    test_write_commands_turn_off_footnotes().await;
    test_done_runs_in_background().await;
    test_write_names_one_task_by_guarded_id().await;
    test_undo_and_add_run_in_background().await;
    test_background_shortcut_keeps_the_terminal().await;
    test_gordon_keeps_the_terminal_and_sends_only_current_task().await;
    test_answer_keeps_the_terminal_and_sends_only_current_task().await;
    test_selection_signal_and_handoff_navigation().await;
    test_handoff_key_preserves_configured_action().await;
    test_sync_issue_background().await;
    test_triage_assign_syncs_with_outcome().await;
    test_triage_keys_and_footer().await;
    test_sync_confirmation_expires().await;
    test_handoff_start_stop_dispatch().await;
    test_started_agent_handoff_s_stops().await;
    test_grouped_handoffs_and_dispatch().await;
    test_project_tab_restores_task_report().await;
    test_project_controls_and_columns().await;
    test_project_zoom().await;
    test_project_collapse().await;
    test_next_queue_inside_zoom().await;
    test_project_tab_async_state().await;
    test_project_overview_actions_are_guarded().await;
    test_project_start_uses_existing_shortcuts().await;
    test_project_selection_survives_refresh_and_id_changes().await;
    test_project_report_preserves_configured_filter().await;
    test_project_jump_marker().await;
    test_brief_key_toggles_floater_for_selected_task().await;
    test_tab_focuses_the_brief_pane().await;
    test_report_menu_refresh_error_keeps_reports().await;
    test_report_menu_refreshes_and_exports_waiting_tasks().await;

    teardown();
  }

  // A terminal that cannot answer a cursor position query, as when the event
  // stream is reading stdin.
  struct NoCursorQuery(TestBackend);

  impl Backend for NoCursorQuery {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
      I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
    {
      self.0.draw(content).map_err(|e| match e {})
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
      self.0.hide_cursor().map_err(|e| match e {})
    }

    fn show_cursor(&mut self) -> io::Result<()> {
      self.0.show_cursor().map_err(|e| match e {})
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
      Err(io::Error::other("The cursor position could not be read within a normal duration"))
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
      self.0.set_cursor_position(position).map_err(|e| match e {})
    }

    fn clear(&mut self) -> io::Result<()> {
      self.0.clear().map_err(|e| match e {})
    }

    fn clear_region(&mut self, clear_type: ratatui::backend::ClearType) -> io::Result<()> {
      self.0.clear_region(clear_type).map_err(|e| match e {})
    }

    fn size(&self) -> io::Result<ratatui::layout::Size> {
      self.0.size().map_err(|e| match e {})
    }

    fn window_size(&mut self) -> io::Result<ratatui::backend::WindowSize> {
      self.0.window_size().map_err(|e| match e {})
    }

    fn flush(&mut self) -> io::Result<()> {
      self.0.flush().map_err(|e| match e {})
    }
  }

  #[test]
  fn test_repaint_all_does_not_read_cursor_position() {
    let mut terminal = Terminal::new(NoCursorQuery(TestBackend::new(20, 4))).unwrap();
    terminal.draw(|f| f.render_widget(Paragraph::new("before"), f.area())).unwrap();
    assert!(terminal.clear().is_err(), "the stub must reject cursor queries");

    repaint_all(&mut terminal).unwrap();
    terminal.draw(|f| f.render_widget(Paragraph::new("after"), f.area())).unwrap();
    assert!(buffer_view(terminal.backend().0.buffer()).contains("after"));
  }

  async fn test_done_runs_in_background() {
    use std::os::unix::fs::PermissionsExt;

    // The stub logs each done and export, makes done slow and leaves the task
    // pending, and hands everything else to the real task.
    let dir = std::env::temp_dir().join(format!("taskwarrior-tui-async-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("calls.log");
    let stub = dir.join("task");
    std::fs::write(
      &stub,
      format!(
        "#!/bin/sh\nfor a in \"$@\"; do\n  case \"$a\" in\n    done) echo done >> '{0}'; sleep 1; exit 0 ;;\n    export) echo export >> '{0}' ;;\n  esac\ndone\nexec task \"$@\"\n",
        log.display()
      ),
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.task_exe = stub.display().to_string();
    app.worker = Some(Worker::spawn());
    let uuid = app.selected_task_uuids()[0];

    async fn next_result(app: &mut TaskwarriorTui) {
      let worker = app.worker.as_mut().unwrap();
      let result = tokio::time::timeout(Duration::from_secs(30), worker.results.recv())
        .await
        .expect("worker result")
        .expect("worker running");
      app.handle_job_result(result).await.unwrap();
    }

    // An export is already queued when `d` is pressed.
    app.update(true).await.unwrap();
    let start = Instant::now();
    app.task_done().unwrap();
    assert!(start.elapsed() < Duration::from_millis(500), "done waited {:?}", start.elapsed());
    assert!(app.task_by_uuid(uuid).is_none(), "row still shown after done");

    next_result(&mut app).await;
    assert!(app.task_by_uuid(uuid).is_none(), "an export queued before done showed the row again");

    next_result(&mut app).await;
    assert_eq!(app.writes_in_flight, 0);

    // The stub left the task pending, so an export after the write shows it.
    app.update(true).await.unwrap();
    next_result(&mut app).await;
    assert!(app.task_by_uuid(uuid).is_some(), "an export after done still hides the row");

    let calls = std::fs::read_to_string(&log).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(calls.lines().collect::<Vec<_>>(), ["export", "done", "export"]);
  }

  async fn test_write_commands_turn_off_footnotes() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("taskwarrior-tui-quiet-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("argv.log");
    let stub = dir.join("task");
    std::fs::write(&stub, format!("#!/bin/sh\necho \"$*\" >> '{}'\n", log.display())).unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.task_exe = stub.display().to_string();
    app.modify.update("due:today", 9, &mut app.changes);
    app.command.update("a note", 6, &mut app.changes);

    app.task_modify().unwrap();
    app.task_annotate().unwrap();
    app.task_start_stop().unwrap();
    app.task_quick_tag().unwrap();
    app.task_priority("H").unwrap();
    app.task_delete().unwrap();
    app.task_done().unwrap();
    app.task_duplicate().unwrap();
    app.task_log().unwrap();
    app.task_undo().unwrap();

    let calls = std::fs::read_to_string(&log).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let calls: Vec<&str> = calls.lines().collect();
    assert_eq!(calls.len(), 10, "{calls:?}");
    for call in calls {
      assert!(call.split(' ').any(|arg| arg == QUIET), "missing {QUIET}: {call}");
    }
  }

  async fn test_write_names_one_task_by_guarded_id() {
    use std::os::unix::fs::PermissionsExt;

    // The stub logs each call. While `miss` exists, a uuid: filter matches
    // nothing, as after taskwarrior renumbers the task.
    let dir = std::env::temp_dir().join(format!("taskwarrior-tui-guard-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("argv.log");
    let miss = dir.join("miss");
    let stub = dir.join("task");
    std::fs::write(
      &stub,
      format!(
        "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$*\" in *uuid:*) [ -e '{}' ] && exit 1 ;; esac\nexit 0\n",
        log.display(),
        miss.display()
      ),
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.task_exe = stub.display().to_string();
    let task = app.task_current().unwrap();
    let (id, uuid) = (task.id().unwrap(), *task.uuid());

    app.task_done().unwrap();
    std::fs::write(&miss, "").unwrap();
    app.task_done().unwrap();

    let calls = std::fs::read_to_string(&log).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let calls: Vec<Vec<&str>> = calls.lines().map(|c| c.split(' ').collect()).collect();
    let (id, guard, uuid) = (id.to_string(), format!("uuid:{uuid}"), uuid.to_string());
    let guarded = [id.as_str(), &guard, "done"];
    let bare = [uuid.as_str(), "done"];
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(calls[0].ends_with(&guarded), "{:?}", calls[0]);
    assert!(calls[1].ends_with(&guarded), "{:?}", calls[1]);
    assert!(calls[2].ends_with(&bare), "a missed id was not retried by uuid: {:?}", calls[2]);
    assert!(app.error.is_none(), "{:?}", app.error);
  }

  async fn test_background_shortcut_keeps_the_terminal() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("taskwarrior-tui-shortcut-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("argv.log");
    let script = dir.join("shortcut.sh");
    std::fs::write(
      &script,
      format!("#!/bin/sh\nsleep 1\necho \"$TASKWARRIOR_TUI_REPORT $*\" >> '{}'\n", log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.worker = Some(Worker::spawn());
    app.config.uda_shortcuts[5] = script.display().to_string();
    app.config.uda_shortcuts_background = vec![5];
    let uuid = app.selected_task_uuids()[0];
    // The foreground path uses this same command builder. A report change must
    // override the parent's environment for the next invocation.
    for report in ["handoffs", "current"] {
      app.report = report.to_string();
      assert!(app.shortcut_command(5).unwrap().status().unwrap().success());
    }
    assert_eq!(std::fs::read_to_string(&log).unwrap(), format!("handoffs {uuid}\ncurrent {uuid}\n"));
    std::fs::remove_file(&log).unwrap();
    app.report = "handoffs".to_string();

    let start = Instant::now();
    tokio::time::timeout(Duration::from_secs(5), app.task_shortcut(5))
      .await
      .expect("shortcut returned")
      .unwrap();
    assert!(start.elapsed() < Duration::from_millis(500), "shortcut waited {:?}", start.elapsed());

    let worker = app.worker.as_mut().unwrap();
    let result = tokio::time::timeout(Duration::from_secs(30), worker.results.recv())
      .await
      .expect("worker result")
      .expect("worker running");
    app.apply_job_result(result);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(calls.trim(), format!("handoffs {uuid}"));
    assert!(app.error.is_none(), "{:?}", app.error);
    assert_eq!(app.writes_in_flight, 0);

    // Slot zero already has config and help entries; exercise its key binding.
    app.report = "next".into();
    app.config.uda_shortcuts[0] = script.display().to_string();
    app.config.uda_shortcuts_background = vec![0];
    app.handle_input(KeyCode::Char('0')).await.unwrap();
    app.wait_for_writes();
    // handle_input also queues a refresh. Its Taskwarrior process must exit
    // before the shared fixture directory is removed by teardown.
    assert!(app.export_in_flight.is_some());
    while app.export_in_flight.is_some() {
      let result = tokio::time::timeout(Duration::from_secs(30), app.worker.as_mut().unwrap().results.recv())
        .await
        .expect("shortcut refresh returned")
        .expect("worker running");
      app.apply_job_result(result);
    }
    assert_eq!(std::fs::read_to_string(&log).unwrap(), format!("handoffs {uuid}\nnext {uuid}\n"));
    std::fs::remove_dir_all(&dir).unwrap();
  }

  async fn test_selected_project_filter_toggle() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    let before = app.filter.as_str().to_string();
    let total = app.tasks.len();
    app.current_selection = app.tasks.iter().position(|task| task.project().is_some()).expect("fixture project");
    let project = app.task_current().unwrap().project().unwrap().to_string();
    app.handle_input(KeyCode::Ctrl('p')).await.unwrap();
    assert!(app.filter.as_str().contains(&format!("project:{}", TaskwarriorTui::escape(&project))));
    assert!(!app.tasks.is_empty());
    assert!(app.tasks.iter().all(|task| {
      task.project().is_some_and(|value| {
        let value = value.to_string();
        value == project || value.starts_with(&format!("{project}."))
      })
    }));
    app.handle_input(KeyCode::Ctrl('p')).await.unwrap();
    assert_eq!(app.filter.as_str(), before);
    assert_eq!(app.tasks.len(), total);

    // Preserve the complete original expression, including disjunctions, and
    // pass quotes and apostrophes through as one Taskwarrior argv value.
    let base = "status:pending or status:waiting ";
    app.filter.update(base, base.len(), &mut app.changes);
    app.current_selection = 0;
    app.tasks[0].set_project(Some("ops.\"quoted\"\\path's"));
    assert!(app.toggle_project_filter());
    assert_eq!(
      app.filter.as_str(),
      "(status:pending or status:waiting) project:\"ops.\\\"quoted\\\"\\\\path's\""
    );
    let filter_arg = format!("rc.report.next.filter={}", app.filter.trim());
    assert!(app.export_command().get_args().any(|arg| arg == filter_arg.as_str()));
    assert!(app.toggle_project_filter());
    assert_eq!(app.filter.as_str(), base);

    app.tasks[0].set_project(None::<String>);
    assert!(app.toggle_project_filter());
    assert!(app.filter.as_str().ends_with("project:\"\""));
    app.tasks.clear();
    assert!(app.toggle_project_filter(), "can remove the filter even with no matches");
    assert_eq!(app.filter.as_str(), base);
    assert!(!app.toggle_project_filter(), "empty selection leaves the filter unchanged");

    // A report change drops the temporary scope instead of restoring another
    // report's filter on the next Ctrl+P.
    app.project_filter_before = Some(base.to_string());
    app.apply_report_request("all").unwrap();
    assert!(app.project_filter_before.is_none());
  }

  async fn test_shortcut_footer_all_views() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.config.uda_legends.insert(
      "next".into(),
      "1 open | 2 triage | ^G gordon | b brief | p report | Q sync | / filter".into(),
    );
    app.config.uda_legends.insert("handoffs".into(), "3 brief | 6 reply".into());
    app.keyconfig.report_menu = KeyCode::Char('p');
    app.keyconfig.sync_issue = KeyCode::Char('Q');
    app.config.uda_legends.insert("custom".into(), "4 custom".into());
    app.report = "custom".into();
    add_tag(&mut app.tasks[app.current_selection], "piotr".into());
    assert!(app.shortcut_legend(160).contains("4 custom"));
    assert!(!app.shortcut_legend(160).contains("6 reply"));
    for width in [80, 160] {
      for (mode, report) in [
        (Mode::Tasks(Action::Report), "next"),
        (Mode::Tasks(Action::Report), "handoffs"),
        (Mode::Tasks(Action::Report), "myprojects"),
        (Mode::Timesheet, "next"),
        (Mode::Calendar, "next"),
      ] {
        app.mode = mode.clone();
        app.report = report.into();
        app.tasks[app.current_selection]
          .tags_mut()
          .as_mut()
          .map(|tags| tags.retain(|tag| tag != "piotr"));
        let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let y = if mode == Mode::Tasks(Action::Report) && report != "myprojects" {
          18
        } else {
          19
        };
        let footer = (0..width).map(|x| terminal.backend().buffer()[(x, y)].symbol()).collect::<String>();
        assert_eq!(footer.trim_end(), app.shortcut_legend(width));
        assert!(footer.trim_end().width() <= usize::from(width));
        if matches!(mode, Mode::Tasks(_)) {
          assert_eq!(footer.matches("Q sync").count(), 1, "{footer}");
          assert!(!footer.contains("S sync"));
          assert!(footer.contains("s act") && footer.contains("b brief"));
          if report == "myprojects" {
            assert!(footer.contains("R report:"));
          } else {
            assert!(footer.contains(&format!("p report: {report}")));
            assert!(!footer.contains("O collapse") && !footer.contains("^O zoom"));
            if width == 160 {
              assert!(footer.contains(if report == "next" { "1 open  2 triage" } else { "3 brief  6 reply" }));
              if report == "next" {
                assert!(footer.contains("^G gordon"));
                assert_eq!(footer.matches("/ filter").count(), 1);
                assert_eq!(footer.matches("b brief").count(), 1);
                assert_eq!(footer.matches("p report").count(), 1);
              }
            }
          }
        } else {
          assert!(!footer.contains(" sync") && !footer.contains(" act") && !footer.contains(" brief"));
          assert!(footer.contains(if mode == Mode::Timesheet { "scroll" } else { "year" }));
          assert!(footer.contains("quit"));
        }
      }
    }
  }

  async fn test_handoff_columns_and_selection_gutter() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.tasks = import(
      r#"[
        {"uuid":"00000000-0000-0000-0000-000000000001","status":"pending","entry":"20260101T000000Z",
         "description":"First title","priority":"H","stream":"unrelated","area":"Workspace","seq":12,"kind":"ack","issue":"OPS-12","result":"Recorded"},
        {"uuid":"00000000-0000-0000-0000-000000000002","status":"pending","entry":"20260101T000000Z",
         "description":"Second title","stream":"unrelated","area":"Workspace","kind":"ack"}
      ]"#
        .as_bytes(),
    )
    .unwrap();
    app.config.uda_selection_indicator = "-> ".into();
    app.config.uda_mark_highlight_indicator = ">>> ".into();
    app.update_task_table_state();

    for report in ["handoffs", "handoffs-area", "handoffs-kind", "handoffs-issue"] {
      app.report = report.into();
      let (rows, labels, columns) = app.get_task_report();
      let expected = vec!["", "Pri", "Area", "Kind", "Issue", "Desc"];
      assert_eq!(labels, expected);
      assert!(!columns.iter().any(|column| column == "seq"));
      assert!(!columns.iter().any(|column| column == "result"));
      assert!(rows.iter().all(|row| row.len() == labels.len()));
      assert!(rows[1][1].is_empty());

      for mode in [TableMode::SingleSelection, TableMode::MultipleSelection] {
        if matches!(mode, TableMode::SingleSelection) {
          app.task_table_state.single_selection();
        } else {
          app.task_table_state.multiple_selection();
          app.task_table_state.mark(Some(0));
        }
        let mut terminal = Terminal::new(TestBackend::new(240, 6)).unwrap();
        terminal.draw(|f| app.draw_task_report(f, f.area())).unwrap();
        let buffer = terminal.backend().buffer();
        let line = |y| (0..240).map(|x| buffer[(x, y)].symbol()).collect::<String>();
        let (header, first, second) = (line(0), line(1), line(2));
        let marker = if matches!(mode, TableMode::SingleSelection) { "-> " } else { ">>> " };
        assert!(first.starts_with(marker), "{report} {first}");
        for (label, value) in [
          ("Pri", "H"),
          ("Area", "Workspace"),
          ("Kind", "ack"),
          ("Issue", "OPS-12"),
          ("Desc", "First title"),
        ] {
          assert_eq!(header.find(label), first.find(value), "{report} {label}");
        }
        assert_eq!(header.find("Area"), second.find("Workspace"));
        assert!(!header.contains("Result") && !first.contains("Recorded"));
        assert!(!header.contains("Seq"));
        assert!(second[..header.find("Area").unwrap()].trim().is_empty());
      }
    }
  }

  async fn test_report_legend_and_pane_fit() {
    let taskrc = std::env::var("TASKRC").unwrap();
    let original = std::fs::read(&taskrc).unwrap();
    let mut overridden = original.clone();
    overridden.extend_from_slice(b"\nuda.taskwarrior-tui.report.next.show-info=false\n");
    std::fs::write(&taskrc, overridden).unwrap();
    let startup = TaskwarriorTui::new("next", false).await;
    std::fs::write(&taskrc, original).unwrap();
    assert!(!startup.unwrap().task_report_info_show, "initial report override ignored");
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.config.uda_legends.insert("next".into(), "1 open | 2 views".into());
    app
      .config
      .uda_legends
      .insert("handoffs".into(), "3 brief | 4 note | 5 promote | 6 reply | 7 ack".into());
    app.task_report_info_show = false;
    for (i, task) in app.tasks.iter_mut().enumerate() {
      *task.description_mut() = format!("pane-row-{i:02}");
    }
    // Match both live task panes. A full page has one header and no spacer.
    for height in [33, 19, 5] {
      app.current_selection = 0;
      app.update_task_table_state();
      let mut terminal = Terminal::new(TestBackend::new(188, height)).unwrap();
      terminal.draw(|f| app.draw(f)).unwrap();
      let buffer = terminal.backend().buffer();
      let line = |y| (0..188).map(|x| buffer[(x, y)].symbol()).collect::<String>();
      assert!(line(2).contains("pane-row-00"), "first task hidden at height {height}: {}", line(2));
      assert!(line(height - 2).starts_with("r report: next"));
      assert!(line(height - 2).contains("1 open  2 views"));
      assert!(!line(height - 2).contains("Filter Tasks"));
      assert_eq!(app.task_report_height, height - 4);
      let visible = usize::from(height - 4).min(app.tasks.len());
      for i in 0..visible {
        assert!(line(i as u16 + 2).contains(&format!("pane-row-{i:02}")));
      }
      if app.tasks.len() > visible {
        assert_eq!(buffer[(187, 2)].symbol(), app.config.uda_scrollbar_indicator);
      }
    }
    for report in ["handoffs-area", "handoffs-kind", "handoffs-issue"] {
      app.report = report.into();
      let command = app.export_command();
      let args: Vec<String> = command.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
      assert!(args.iter().any(|arg| arg.starts_with("rc.report.handoffs.filter=")));
      assert!(!args.iter().any(|arg| arg.starts_with(&format!("rc.report.{report}.filter="))));
      if app.task_version >= *TASKWARRIOR_VERSION_SUPPORTED {
        assert_eq!(args.last().map(String::as_str), Some("handoffs"));
      }
    }
    app.report = "handoffs".into();
    app.current_selection = app.tasks.len() - 1;
    app.update_task_table_state();
    app.task_report_info_show = true;
    app.task_info_location_override = Some(TaskInfoLocation::Right);
    let mut terminal = Terminal::new(TestBackend::new(188, 19)).unwrap();
    terminal.draw(|f| app.draw(f)).unwrap();
    let view = buffer_view(terminal.backend().buffer());
    assert!(view.contains("5 promote  6 reply  7 ack"));
    assert!(view.contains(&format!("pane-row-{:02}", app.tasks.len() - 1)));

    // Growing the pane must reveal the first row again when all tasks fit.
    let mut terminal = Terminal::new(TestBackend::new(188, 33)).unwrap();
    terminal.draw(|f| app.draw(f)).unwrap();
    let buffer = terminal.backend().buffer();
    let first_row = (0..94).map(|x| buffer[(x, 2)].symbol()).collect::<String>();
    assert!(first_row.contains("pane-row-00"), "stale scroll offset: {first_row}");

    // A shortcut request uses the same report selection path as the menu.
    app.config.uda_report_contexts.insert("all".into(), "none".into());
    app.config.uda_report_show_info.insert("all".into(), true);
    app.current_context_filter = "+hidden-by-context".into();
    app.apply_report_request("all").unwrap();
    assert_eq!(app.report, "all");
    assert!(app.current_context_filter.is_empty());
    assert!(app.task_report_info_show);
    assert!(app.tasks.is_empty(), "old report rows retained during switch");
    let stale = JobResult::Export {
      seq: app.report_export_floor - 1,
      desc: "old report".into(),
      output: std::process::Command::new("true").output(),
    };
    assert!(!app.apply_job_result(stale), "old report export applied after switch");
    assert!(app.export_command().get_args().any(|arg| arg == "rc.context=none"));
    app.update(true).await.unwrap();
    assert!(!app.tasks.is_empty());
    app.apply_report_request("next").unwrap();
    assert_eq!(app.report, "next");
    assert_eq!(app.task_report_info_show, app.config.uda_task_report_info_show);
    assert!(app.apply_report_request("not-a-configured-report").is_err());
    assert_eq!(app.report, "next");
  }

  async fn test_undo_and_add_run_in_background() {
    use std::os::unix::fs::PermissionsExt;

    let undone = Uuid::new_v4();
    let dir = std::env::temp_dir().join(format!("taskwarrior-tui-undo-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let stub = dir.join("task");
    std::fs::write(
      &stub,
      format!(
        "#!/bin/sh\nfor a in \"$@\"; do\n  case \"$a\" in\n    undo) sleep 1; echo '{undone} Update property'; exit 0 ;;\n    add) sleep 1; echo 'Created task 7.'; exit 0 ;;\n  esac\ndone\nexit 0\n"
      ),
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.task_exe = stub.display().to_string();
    app.worker = Some(Worker::spawn());
    app.config.uda_task_report_jump_to_task_on_add = true;
    app.command.update("a new task", 10, &mut app.changes);

    let start = Instant::now();
    app.task_undo().unwrap();
    app.task_add().unwrap();
    assert!(start.elapsed() < Duration::from_millis(500), "undo and add waited {:?}", start.elapsed());

    for _ in 0..2 {
      let worker = app.worker.as_mut().unwrap();
      let result = tokio::time::timeout(Duration::from_secs(30), worker.results.recv())
        .await
        .expect("worker result")
        .expect("worker running");
      app.apply_job_result(result);
    }
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(app.current_selection_uuid, Some(undone));
    assert_eq!(app.current_selection_id, Some(7));
    assert_eq!(app.writes_in_flight, 0);
  }

  async fn test_task_tags() {
    // testing tags
    let app = TaskwarriorTui::new("next", false).await.unwrap();
    let task = app.task_by_id(1).unwrap();

    let tags = vec!["PENDING".to_string(), "PRIORITY".to_string()];

    for tag in tags {
      assert!(task.tags().unwrap().contains(&tag));
    }

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    let task = app.task_by_id(11).unwrap();
    let tags = ["finance", "UNBLOCKED", "PENDING", "TAGGED", "UDA"]
      .iter()
      .map(ToString::to_string)
      .collect::<Vec<String>>();
    for tag in tags {
      assert!(task.tags().unwrap().contains(&tag));
    }

    if let Some(task) = app.task_by_id(11) {
      let i = app.task_index_by_uuid(*task.uuid()).unwrap_or_default();
      app.current_selection = i;
      app.current_selection_id = None;
      app.current_selection_uuid = None;
    }

    app.task_quick_tag().unwrap();
    app.update(true).await.unwrap();

    let task = app.task_by_id(11).unwrap();
    let tags = ["next", "finance", "UNBLOCKED", "PENDING", "TAGGED", "UDA"]
      .iter()
      .map(ToString::to_string)
      .collect::<Vec<String>>();
    for tag in tags {
      assert!(task.tags().unwrap().contains(&tag));
    }

    app.task_quick_tag().unwrap();
    app.update(true).await.unwrap();

    let task = app.task_by_id(11).unwrap();
    let tags = ["finance", "UNBLOCKED", "PENDING", "TAGGED", "UDA"]
      .iter()
      .map(ToString::to_string)
      .collect::<Vec<String>>();
    for tag in tags {
      assert!(task.tags().unwrap().contains(&tag));
    }
  }

  async fn test_task_style() {
    let app = TaskwarriorTui::new("next", false).await.unwrap();
    let task = app.task_by_id(1).unwrap();
    for r in vec![
      "active",
      "blocked",
      "blocking",
      "completed",
      "deleted",
      "due",
      "due.today",
      "keyword.",
      "overdue",
      "project.",
      "recurring",
      "scheduled",
      "tag.",
      "tagged",
      "uda.",
    ] {
      assert!(app.config.rule_precedence_color.contains(&r.to_string()));
    }
    let style = app.style_for_task(&task);

    assert_eq!(style, Style::default());

    let task = app.task_by_id(11).unwrap();
    let style = app.style_for_task(&task);
  }

  async fn test_handoff_key_preserves_configured_action() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    let (jobs, queue) = std::sync::mpsc::channel();
    let (_sender, results) = tokio::sync::mpsc::unbounded_channel();
    app.worker = Some(Worker { jobs, results });
    app.current_selection = 0;
    add_tag(&mut app.tasks[0], "piotr".into());
    app.handle_input(KeyCode::Char('S')).await.unwrap();
    let writes: Vec<_> = queue
      .try_iter()
      .filter_map(|(_, job)| if let Job::Write(write) = job { Some(write) } else { None })
      .collect();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].label, "Handoff");
    app.keyconfig.sync_issue = KeyCode::Ctrl('s');
    app.tasks[0]
      .uda_mut()
      .insert("linear_issue_id".into(), UDAValue::Str("DEVOPS-123".into()));
    assert!(app.task_sync_issue().is_err());
    app.config.uda_sync_issue_command = "~/sync --task".into();
    app.handle_input(KeyCode::Ctrl('s')).await.unwrap();
    assert!(
      queue
        .try_iter()
        .any(|(_, job)| matches!(job, Job::Write(write) if write.label == "Sync issue"))
    );
    queue.try_iter().for_each(drop);
    let uuid = *app.tasks[0].uuid();
    app.marked.insert(*app.tasks[1].uuid());
    app.task_sync_issue().unwrap();
    let (_, Job::Write(write)) = queue.try_recv().unwrap() else {
      panic!("expected sync write")
    };
    assert_eq!(
      write.cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>(),
      vec!["--task", &uuid.to_string()]
    );
    app.tasks[0].uda_mut().remove("linear_issue_id");
    assert!(app.task_sync_issue().is_err());
    add_tag(&mut app.tasks[0], "view".into());
    app.tasks[0].uda_mut().insert("view_key".into(), UDAValue::Str("issue:DEVOPS-123".into()));
    assert!(app.task_sync_issue().is_ok());
    app.tasks[0].uda_mut().remove("view_key");
    app.tasks[0].uda_mut().insert("view_issue".into(), UDAValue::Str("DEVOPS-123".into()));
    assert!(app.task_sync_issue().is_ok());
    let latest = app.sync_status.clone().unwrap();
    app.finish_sync(latest.0 - 1, "Sync issue", true);
    assert_eq!(app.sync_status.as_ref(), Some(&latest));
    app.finish_sync(latest.0, "Other write", true);
    assert_eq!(app.sync_status.as_ref(), Some(&latest));
    app.finish_sync(latest.0, "Sync issue", true);
    assert!(matches!(&app.sync_status, Some((seq, issue, Some(_))) if *seq == latest.0 && issue == "DEVOPS-123"));
    app.tasks[0].uda_mut().insert("view_kind".into(), UDAValue::Str("project".into()));
    assert!(app.task_sync_issue().is_err());
  }

  async fn test_triage_assign_syncs_with_outcome() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    let (jobs, queue) = std::sync::mpsc::channel();
    let (_sender, results) = tokio::sync::mpsc::unbounded_channel();
    app.worker = Some(Worker { jobs, results });
    app.report = "triage".into();
    app.current_selection = 0;
    app.config.uda_sync_issue_command = "~/sync --task".into();
    app.tasks[0].uda_mut().insert("linear_issue_id".into(), UDAValue::Str("ENG-1".into()));
    let task = app.task_current().unwrap();
    let outcome = std::path::Path::new("/tmp/outcome.txt");
    let args = |command: std::process::Command| command.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>();
    let assign = args(app.linear_triage_command("assign", "ENG-1", &task, outcome));
    assert_eq!(assign[0], "-c");
    assert_eq!(assign[2..], ["assign", "ENG-1", "/tmp/outcome.txt", task.description()]);
    assert_eq!(
      args(app.linear_triage_command("details", "ENG-1", &task, outcome))[2..],
      ["details", "ENG-1"]
    );
    for action in ["accept", "decline"] {
      assert_eq!(
        args(app.linear_triage_command(action, "ENG-1", &task, outcome))[2..],
        [action, "ENG-1", "/tmp/outcome.txt", task.description()]
      );
    }

    // Cancelled or failed: no outcome line, no sync.
    for label in [None, Some(" \n".to_string())] {
      app.sync_after_triage(label).unwrap();
      assert!(app.sync_status.is_none());
      assert!(queue.try_recv().is_err());
    }

    app.sync_after_triage(Some("ENG-1 → Dmytro, draft queued\n".into())).unwrap();
    let (_, Job::Write(write)) = queue.try_recv().unwrap() else {
      panic!("expected sync write")
    };
    assert_eq!(write.label, "Sync issue");
    assert_eq!(
      write.cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>(),
      vec!["--task".to_string(), task.uuid().to_string()]
    );
    assert!(matches!(&app.sync_status, Some((_, label, None)) if label == "ENG-1 → Dmytro, draft queued"));
    let mut terminal = Terminal::new(TestBackend::new(160, 20)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let footer = (0..20)
      .map(|y| (0..160).map(|x| terminal.backend().buffer()[(x, y)].symbol()).collect::<String>())
      .find(|row| row.contains("[Syncing"))
      .unwrap_or_default();
    assert!(footer.contains("[Syncing ENG-1 → Dmytro, draft queued…]"), "{footer}");
    assert!(footer.contains("7 assign") && footer.contains("z details"), "{footer}");
  }

  #[test]
  fn test_linear_details_resolves_the_selected_row() {
    let tasks = import(
      r#"[
        {"uuid":"00000000-0000-0000-0000-000000000001","status":"pending","entry":"20260101T000000Z",
         "description":"Linked task","linear_issue_id":" ENG-1 "},
        {"uuid":"00000000-0000-0000-0000-000000000002","status":"pending","entry":"20260101T000000Z",
         "description":"Local task","linear_issue_id":" "},
        {"uuid":"00000000-0000-0000-0000-000000000003","status":"pending","entry":"20260101T000000Z",
         "description":"Issue mirror","tags":["view"],"view_issue":"ENG-2"},
        {"uuid":"00000000-0000-0000-0000-000000000004","status":"pending","entry":"20260101T000000Z",
         "description":"Older issue mirror","tags":["view"],"view_key":"issue:ENG-3"},
        {"uuid":"00000000-0000-0000-0000-000000000005","status":"pending","entry":"20260101T000000Z",
         "description":"Project header","view_kind":"project","linear_issue_id":"ENG-4"}
      ]"#
        .as_bytes(),
    )
    .unwrap();
    assert_eq!(
      tasks.iter().map(TaskwarriorTui::linked_linear_issue).collect::<Vec<_>>(),
      [Some("ENG-1"), None, Some("ENG-2"), Some("ENG-3"), None]
    );
  }

  async fn test_triage_keys_and_footer() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    let (jobs, queue) = std::sync::mpsc::channel();
    let (_sender, results) = tokio::sync::mpsc::unbounded_channel();
    app.worker = Some(Worker { jobs, results });
    app.keyconfig = KeyConfig::default();
    app.config.uda_legends.insert(
      "default".into(),
      "0 jump  1 open  2 reply  3 sync  4 spawn  5 claude  6 codex  7 backlog  8 issue  9 later  b brief  r reports  ^R refresh  ^P project  ^G gordon".into(),
    );
    app.config.uda_sync_issue_command = "~/sync --task".into();

    // Outside Triage every key keeps its usual handler.
    assert_eq!(app.triage_key(KeyCode::Char('7')), TriageKey::Usual);
    app.report = "triage".into();
    for (key, action) in [('3', "accept"), ('5', "decline"), ('7', "assign"), ('z', "details"), ('Z', "details")] {
      assert_eq!(app.triage_key(KeyCode::Char(key)), TriageKey::Linear(action), "{key}");
    }
    for key in ['0', '2', '6', '8', 's', 'd', 'b'] {
      assert_eq!(app.triage_key(KeyCode::Char(key)), TriageKey::Inert, "{key}");
    }
    for key in ['1', '4', '9', 'j', '/'] {
      assert_eq!(app.triage_key(KeyCode::Char(key)), TriageKey::Usual, "{key}");
    }

    // An inert key starts nothing and raises no error.
    app.mode = Mode::Tasks(Action::Report);
    for key in ['0', '2', '6', '8', 'd', 'b'] {
      app.handle_input(KeyCode::Char(key)).await.unwrap();
      assert!(queue.try_recv().is_err(), "{key} queued a job");
      assert_eq!(app.mode, Mode::Tasks(Action::Report), "{key}");
      assert!(app.error.is_none(), "{key}: {:?}", app.error);
    }

    let footer = app.shortcut_legend(400);
    assert!(
      footer.contains("r report: triage  S sync  1 open  3 accept  4 spawn  5 decline  7 assign  9 later  z details  / filter"),
      "{footer}"
    );
    for absent in [
      "s act",
      "b brief",
      "d done",
      "0 jump",
      "2 reply",
      "3 sync",
      "5 claude",
      "6 codex",
      "7 backlog",
      "8 issue",
    ] {
      assert!(!footer.contains(absent), "{absent} in {footer}");
    }
    // A narrow footer keeps the triage actions.
    let narrow = app.shortcut_legend(70);
    assert!(narrow.contains("3 accept  5 decline  7 assign  z details"), "{narrow}");

    // Other views keep their legend, still in key order.
    app.report = "next".into();
    let footer = app.shortcut_legend(400);
    assert!(footer.contains("s act") && footer.contains("d done"), "{footer}");
    assert!(
      footer.contains("0 jump  1 open  2 reply  3 sync  4 spawn  5 claude  6 codex  7 backlog  8 issue  9 later"),
      "{footer}"
    );
  }

  async fn test_sync_issue_background() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("tui-sync-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("sync helper");
    let log = dir.join("args");
    std::fs::write(&script, format!("#!/bin/sh\nsleep 1\nprintf '%s\\n' \"$@\" > '{}'\n", log.display())).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.worker = Some(Worker::spawn());
    let uuid = *app.tasks[0].uuid();
    app.tasks[0]
      .uda_mut()
      .insert("linear_issue_id".into(), UDAValue::Str("DEVOPS-123".into()));
    app.config.uda_sync_issue_command = format!("'{}' --task", script.display());
    let start = Instant::now();
    app.handle_input(KeyCode::Char('S')).await.unwrap();
    assert!(start.elapsed() < Duration::from_millis(500));
    assert_eq!(app.mode, Mode::Tasks(Action::Report));
    for width in [80, 160] {
      let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
      for report in ["next", "myprojects"] {
        app.report = report.into();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let row = if report == "myprojects" { 19 } else { 18 };
        let footer = (0..width).map(|x| buffer[(x, row)].symbol()).collect::<String>();
        let title = (0..width).map(|x| buffer[(x, 0)].symbol()).collect::<String>();
        assert!(footer.contains("S sync [Syncing DEVOPS-123…]"), "{footer}");
        assert!(title.contains(if report == "myprojects" { "project workspace" } else { "next" }));
        assert!(title.contains("[none]"));
      }
    }
    app.report = "next".into();
    for _ in 0..2 {
      let result = tokio::time::timeout(Duration::from_secs(30), app.worker.as_mut().unwrap().results.recv())
        .await
        .unwrap()
        .unwrap();
      app.handle_job_result(result).await.unwrap();
    }
    assert_eq!(app.task_current().unwrap().uuid(), &uuid);
    assert_eq!(std::fs::read_to_string(&log).unwrap(), format!("--task\n{uuid}\n"));
    assert!(app.error.is_none(), "{:?}", app.error);
    for width in [80, 160] {
      let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
      for report in ["next", "myprojects"] {
        app.report = report.into();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let row = if report == "myprojects" { 19 } else { 18 };
        let footer = (0..width).map(|x| terminal.backend().buffer()[(x, row)].symbol()).collect::<String>();
        assert!(footer.contains("S sync [Synced DEVOPS-123]"), "{footer}");
      }
    }
    app.report = "next".into();
    app.tasks[app.current_selection]
      .uda_mut()
      .insert("linear_issue_id".into(), UDAValue::Str("DEVOPS-123".into()));
    app.config.uda_sync_issue_command = "/bin/false".into();
    app.keyconfig = KeyConfig::new("uda.taskwarrior-tui.keyconfig.sync-issue Ctrl+s\n").unwrap();
    app.handle_input(KeyCode::Ctrl('s')).await.unwrap();
    assert!(app.sync_status.as_ref().is_some_and(|(_, _, deadline)| deadline.is_none()));
    for width in [80, 160] {
      let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
      terminal.draw(|frame| app.draw(frame)).unwrap();
      let footer = (0..width).map(|x| terminal.backend().buffer()[(x, 18)].symbol()).collect::<String>();
      assert!(footer.contains("^S sync [Syncing DEVOPS-123…]"), "{footer}");
    }
    app.wait_for_writes();
    assert!(app.error.as_ref().is_some_and(|error| error.contains("Sync issue failed")));
    assert!(app.sync_status.is_none());
    assert_eq!(app.mode, Mode::Tasks(Action::Error));
    std::fs::remove_dir_all(dir).unwrap();
  }

  async fn test_sync_confirmation_expires() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    let now = Instant::now();

    // An arbitrarily long running helper remains visible, and an older write
    // cannot complete or expire the newly selected issue.
    app.sync_status = Some((2, "DEMO-2".into(), None));
    app.expire_sync(now + Duration::from_secs(60));
    app.finish_sync(1, "Sync issue", true);
    app.finish_sync(2, "Other write", true);
    assert_eq!(app.sync_status, Some((2, "DEMO-2".into(), None)));
    app.finish_sync(2, "Sync issue", true);
    let deadline = app.sync_status.as_ref().unwrap().2.unwrap();
    assert!(deadline >= now + SYNC_CONFIRMATION_DURATION);

    for width in [80, 160] {
      for report in ["next", "myprojects"] {
        app.report = report.into();
        app.sync_status = None;
        let normal = app.shortcut_legend(width);
        app.sync_status = Some((2, "DEMO-2".into(), Some(deadline)));
        app.expire_sync(deadline - Duration::from_millis(1));
        let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let row = if report == "myprojects" { 19 } else { 18 };
        let buffer = terminal.backend().buffer();
        let footer = (0..width).map(|x| buffer[(x, row)].symbol()).collect::<String>();
        let confirmation = footer.find("[Synced DEMO-2]").unwrap();
        assert!(buffer[(confirmation as u16, row)].modifier.contains(Modifier::SLOW_BLINK));
        assert!(!buffer[(0, row)].modifier.contains(Modifier::SLOW_BLINK));
        app.expire_sync(deadline);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let footer = (0..width).map(|x| terminal.backend().buffer()[(x, row)].symbol()).collect::<String>();
        assert_eq!(footer.trim_end(), normal);
      }
    }

    app.sync_status = Some((3, "DEMO-3".into(), None));
    app.finish_sync(2, "Sync issue", true);
    app.expire_sync(deadline + Duration::from_secs(1));
    assert_eq!(app.sync_status, Some((3, "DEMO-3".into(), None)));
  }

  async fn test_handoff_start_stop_dispatch() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    let (jobs, queue) = std::sync::mpsc::channel();
    let (_sender, results) = tokio::sync::mpsc::unbounded_channel();
    app.worker = Some(Worker { jobs, results });
    app.report = "handoffs".into();
    app.current_selection = 0;
    add_tag(&mut app.tasks[0], "piotr".into());
    let uuid = app.tasks[0].uuid().to_string();
    for (active, action) in [(false, "start"), (true, "stop")] {
      app.tasks[0].set_start(if active { Some(chrono::Utc::now().naive_utc()) } else { None });
      app.handle_input(KeyCode::Char('s')).await.unwrap();
      let write = queue
        .try_iter()
        .find_map(|(_, job)| match job {
          Job::Write(w) => Some(w),
          _ => None,
        })
        .expect("expected start/stop write");
      assert_eq!(write.label, "Start/stop");
      let args: Vec<_> = write.cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
      assert!(args.iter().any(|a| a == action));
      assert!(args.iter().any(|a| a == &uuid || a == &format!("uuid:{uuid}")));
      assert_eq!(
        write
          .cmd
          .get_envs()
          .any(|(key, value)| key == "HANDOFF_SWITCH" && value == Some(std::ffi::OsStr::new("1"))),
        active
      );
      assert!(
        queue.try_iter().all(|(_, job)| !matches!(job, Job::Write(_))),
        "start/stop must not queue navigation"
      );
    }
    // A started Projects source or header must stop instead of opening a shortcut.
    app.report = "myprojects".into();
    app.tasks[0].tags_mut().as_mut().unwrap().retain(|tag| tag != "piotr");
    add_tag(&mut app.tasks[0], "view".into());
    app.tasks[0]
      .uda_mut()
      .insert("view_key".into(), task_hookrs::uda::UDAValue::Str("issue:example".into()));
    app.handle_input(KeyCode::Char('s')).await.unwrap();
    let writes: Vec<_> = queue
      .try_iter()
      .filter_map(|(_, job)| if let Job::Write(write) = job { Some(write) } else { None })
      .collect();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].label, "Start/stop");
    assert!(writes[0].cmd.get_args().any(|arg| arg == "stop"));
    assert!(!writes[0].cmd.get_envs().any(|(key, _)| key == "HANDOFF_SWITCH"));
    app.tasks[0].uda_mut().insert("view_kind".into(), UDAValue::Str("project".into()));
    app.handle_input(KeyCode::Char('s')).await.unwrap();
    let writes: Vec<_> = queue
      .try_iter()
      .filter_map(|(_, job)| if let Job::Write(write) = job { Some(write) } else { None })
      .collect();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].label, "Start/stop");
    assert!(writes[0].cmd.get_args().any(|arg| arg == "stop"));
  }

  async fn test_started_agent_handoff_s_stops() {
    use task_hookrs::annotation::Annotation;
    for note in [
      "agent: old-name",
      "agent-brief: do work",
      "cmd: ~/.claude/scripts/__spawn_agent.sh --name worker",
    ] {
      let mut app = TaskwarriorTui::new("next", false).await.unwrap();
      let (jobs, queue) = std::sync::mpsc::channel();
      let (_sender, results) = tokio::sync::mpsc::unbounded_channel();
      app.worker = Some(Worker { jobs, results });
      app.report = "handoffs".into();
      app.current_selection = 0;
      add_tag(&mut app.tasks[0], "piotr".into());
      app.tasks[0].set_start(Some(chrono::Utc::now().naive_utc()));
      let entry = app.tasks[0].entry().clone();
      app.tasks[0].set_annotations::<_, Annotation>(Some(vec![Annotation::new(entry, note.into())]));
      app.handle_input(KeyCode::Char('s')).await.unwrap();
      let write = queue
        .try_iter()
        .find_map(|(_, job)| match job {
          Job::Write(w) => Some(w),
          _ => None,
        })
        .unwrap();
      assert_eq!(write.label, "Start/stop");
      assert!(write.cmd.get_args().any(|arg| arg == "stop"));
      assert!(
        write
          .cmd
          .get_envs()
          .any(|(key, value)| key == "HANDOFF_SWITCH" && value == Some(std::ffi::OsStr::new("1")))
      );
      assert!(queue.try_iter().all(|(_, job)| !matches!(job, Job::Write(_))));
    }
  }

  async fn test_grouped_handoffs_and_dispatch() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    let mut standing = app.tasks[0].clone();
    standing.set_project(Some("ci-infrastructure-improvements"));
    add_tag(&mut standing, "view".into());
    let mut high_old = app.tasks[1].clone();
    high_old.set_project(Some("ci-infrastructure-improvements"));
    high_old.set_priority(Some("H"));
    add_tag(&mut high_old, "piotr".into());
    let mut high_new = app.tasks[2].clone();
    high_new.set_project(Some("ci-infrastructure-improvements"));
    high_new.set_priority(Some("H"));
    add_tag(&mut high_new, "piotr".into());
    *high_old.entry_mut() = Date::from(NaiveDate::from_ymd_opt(2020, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap());
    *high_new.entry_mut() = Date::from(NaiveDate::from_ymd_opt(2021, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap());
    let mut low = app.tasks[3].clone();
    low.set_project(Some("ci-infrastructure-improvements"));
    low.set_priority(Some("L"));
    add_tag(&mut low, "piotr".into());
    let mut admin = app.tasks[4].clone();
    admin.set_project(Some("admin"));
    add_tag(&mut admin, "piotr".into());
    let mut no_project = app.tasks[5].clone();
    no_project.set_project(None::<String>);
    add_tag(&mut no_project, "piotr".into());
    let expected = [
      standing.uuid(),
      high_new.uuid(),
      high_old.uuid(),
      low.uuid(),
      admin.uuid(),
      no_project.uuid(),
    ]
    .map(|u| *u);
    app.tasks = crate::project_tree::group(vec![low, standing, admin, high_old, no_project, high_new]);
    assert_eq!(app.tasks.iter().map(|t| *t.uuid()).collect::<Vec<_>>(), expected);
    app.report = "myprojects".into();
    let (jobs, queue) = std::sync::mpsc::channel();
    let (_sender, results) = tokio::sync::mpsc::unbounded_channel();
    app.worker = Some(Worker { jobs, results });
    app.current_selection = 1;
    app.handle_input(KeyCode::Char('s')).await.unwrap();
    let (_, Job::Write(write)) = queue.try_recv().unwrap() else {
      panic!("expected start/stop")
    };
    assert_eq!(write.label, "Start/stop");
    assert!(write.cmd.get_args().any(|a| a == "start"));
    assert!(write.cmd.get_args().any(|a| a == format!("uuid:{}", expected[1]).as_str()));
    app.config.uda_task_report_prompt_on_done = false;
    app.handle_input(app.keyconfig.done).await.unwrap();
    let write = queue
      .try_iter()
      .find_map(|(_, job)| match job {
        Job::Write(w) => Some(w),
        _ => None,
      })
      .expect("expected done");
    assert_eq!(write.label, "Done");
    assert!(write.cmd.get_args().any(|a| a == "done"));
    app.current_selection = 0;
    app.handle_input(KeyCode::Char('b')).await.unwrap();
    // A refresh may have queued an export after done.
    let write = queue
      .try_iter()
      .find_map(|(_, job)| match job {
        Job::Write(w) => Some(w),
        _ => None,
      })
      .unwrap();
    assert_eq!(write.label, "Brief");
    assert!(write.cmd.get_args().any(|a| a == expected[0].to_string().as_str()));
  }

  #[tokio::test]
  async fn test_linear_triage_view_cycle() {
    let taskrc = std::env::var("TASKRC").unwrap();
    let original = std::fs::read(&taskrc).unwrap();
    let mut configured = original.clone();
    configured.extend_from_slice(
      b"\nreport.triage.columns=id,description\nreport.triage.filter=status:pending +linear_triage\nuda.taskwarrior-tui.report.triage.context=none\n",
    );
    std::fs::write(&taskrc, configured).unwrap();
    let result: Result<Vec<(Mode, String)>> = async {
      let mut app = TaskwarriorTui::new("next", false).await?;
      let next = app.keyconfig.next_tab;
      let previous = app.keyconfig.previous_tab;
      let mut views = Vec::new();
      for key in [next, next, next, previous, previous, previous] {
        app.handle_input(key).await?;
        views.push((app.mode.clone(), app.report.clone()));
      }
      Ok(views)
    }
    .await;
    std::fs::write(&taskrc, original).unwrap();
    let report = Mode::Tasks(Action::Report);
    assert_eq!(
      result.unwrap(),
      [
        (report.clone(), "myprojects".into()),
        (report.clone(), "triage".into()),
        (Mode::Timesheet, "triage".into()),
        (report.clone(), "triage".into()),
        (report.clone(), "myprojects".into()),
        (report, "next".into()),
      ]
    );
  }

  async fn test_project_tab_restores_task_report() {
    let startup = TaskwarriorTui::new("myprojects", false).await.unwrap();
    assert!(startup.error.is_none(), "unconfigured Projects startup failed: {:?}", startup.error);
    assert!(startup.filter.as_str().contains("+view"));
    assert!(!startup.export_command().get_args().any(|arg| arg.to_string_lossy().contains("(  )")));
    let custom = "report.myprojects.filter project:chosen +view\n";
    assert_eq!(TaskwarriorTui::with_project_defaults(custom), custom);
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.filter.update("status:pending", 14, &mut app.changes);
    app.update(true).await.unwrap();
    app.current_selection = 1;
    let selected = *app.task_current().unwrap().uuid();
    app.marked.insert(selected);
    app.task_report_info_show = false;
    let before = app.filter.as_str().to_string();
    app.handle_input(app.keyconfig.next_tab).await.unwrap();
    assert_eq!(app.report, "myprojects");
    assert_eq!(app.mode, Mode::Tasks(Action::Report));
    assert!(app.tasks_tab.as_ref().unwrap().marked.contains(&selected));
    assert!(app.filter.as_str().contains("+view"), "missing report uses scoped project default");
    assert_eq!(app.project_report, "next", "Projects opens on its first report");
    app.handle_input(KeyCode::Char('R')).await.unwrap();
    assert_eq!(app.project_report, "todo");
    app.handle_input(app.keyconfig.previous_tab).await.unwrap();
    assert_eq!(app.report, "next");
    assert_eq!(app.filter.as_str(), before);
    assert_eq!(*app.task_current().unwrap().uuid(), selected);
    assert!(app.marked.contains(&selected));
    assert!(!app.task_report_info_show);
    app.handle_input(app.keyconfig.next_tab).await.unwrap();
    assert_eq!(app.project_report, "todo", "the report survives a tab round trip");
    assert_eq!(app.project_options.hide_statuses, ["Triage", "Backlog", "Parked"]);
    app.handle_input(app.keyconfig.next_tab).await.unwrap();
    assert_eq!(app.mode, Mode::Timesheet);
    app.handle_input(app.keyconfig.previous_tab).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::Report));
    assert_eq!(app.report, "myprojects");

    // The old Tasks response cannot populate the project view after a switch.
    let output = app.export_command().output().unwrap();
    let before = app.tasks.iter().map(|task| *task.uuid()).collect::<Vec<_>>();
    app.report_export_floor = 10;
    assert!(!app.apply_job_result(JobResult::Export {
      seq: 9,
      desc: "stale Tasks export".into(),
      output: Ok(output)
    }));
    assert_eq!(app.tasks.iter().map(|task| *task.uuid()).collect::<Vec<_>>(), before);
  }

  async fn test_project_collapse() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.report = "myprojects".into();
    let mut header = app.tasks[0].clone();
    header.set_project(Some("alpha"));
    header.set_tags(Some(vec!["view".to_string()]));
    header.uda_mut().insert("view_key".into(), UDAValue::Str("local:alpha".into()));
    header.uda_mut().insert("view_kind".into(), UDAValue::Str("project".into()));
    let mut child = app.tasks[1].clone();
    child.set_project(Some("alpha"));
    child.set_tags(Some(vec!["work".to_string()]));
    let mut second = app.tasks[2].clone();
    second.set_project(Some("alpha"));
    second.set_tags(Some(vec!["work".to_string()]));
    let mut unmatched = app.tasks[3].clone();
    unmatched.set_project(None::<String>);
    unmatched.set_tags(Some(vec!["work".to_string()]));
    let header_id = *header.uuid();
    app.project_input = vec![header, child, second, unmatched];
    app.tasks = crate::project_tree::arrange(app.project_input.clone(), &app.project_options);
    app.current_selection = 1;
    app.handle_input(KeyCode::Char('O')).await.unwrap();
    assert_eq!(app.tasks.len(), 1);
    assert_eq!(app.project_unsorted_count, 1);
    assert_eq!(*app.task_current().unwrap().uuid(), header_id);
    assert_eq!(app.get_task_report().0.last().unwrap()[1], "Unsorted (1)");
    app.handle_input(KeyCode::Ctrl('o')).await.unwrap();
    assert_eq!(app.tasks.len(), 3);
    app.handle_input(KeyCode::Esc).await.unwrap();
    assert_eq!(*app.task_current().unwrap().uuid(), header_id);
    app.task_report_bottom();
    assert_eq!(app.current_selection, 1);
    let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    app.handle_input(app.keyconfig.delete).await.unwrap();
    assert_eq!(app.current_selection, 1);
    app.handle_input(KeyCode::Ctrl('o')).await.unwrap();
    assert_eq!(app.tasks.len(), 1);
    assert!(matches!(app.project_zoom, Some((crate::project_tree::ProjectGroup::Unsorted, None))));
    app.handle_input(KeyCode::Esc).await.unwrap();
    assert_eq!(app.current_selection, 1);
    app.handle_input(KeyCode::Char('O')).await.unwrap();
    assert_eq!(app.tasks.len(), 4);
    assert_eq!(app.current_selection, 3);
  }

  async fn test_project_zoom() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.report = "myprojects".into();
    let mut header = app.tasks[0].clone();
    header.set_project(Some("alpha"));
    header.set_tags(Some(vec!["view".to_string()]));
    header.uda_mut().insert("view_key".into(), UDAValue::Str("standing:alpha".into()));
    let mut child = app.tasks[1].clone();
    child.set_project(Some("admin"));
    child.set_tags(Some(vec!["piotr".to_string()]));
    child.uda_mut().insert("view_project".into(), UDAValue::Str("alpha".into()));
    let selected = *child.uuid();
    let mut other = app.tasks[2].clone();
    other.set_project(Some("beta"));
    other.set_tags(Some(vec!["view".to_string()]));
    other.uda_mut().insert("view_key".into(), UDAValue::Str("standing:beta".into()));
    app.project_input = vec![header, child, other];
    app.tasks = crate::project_tree::arrange(app.project_input.clone(), &app.project_options);
    app.current_selection = app.task_index_by_uuid(selected).unwrap();
    app.handle_input(KeyCode::Ctrl('o')).await.unwrap();
    assert_eq!(app.tasks.len(), 2);
    assert_eq!(*app.task_current().unwrap().uuid(), selected);
    assert!(app.project_zoom.is_some());
    while app.project_report != "handoffs" {
      app.handle_input(KeyCode::Char('R')).await.unwrap();
    }
    assert_eq!(app.tasks.len(), 2, "zoom holds while reports change");
    assert!(app.project_options.handoffs_only);
    app.handle_input(KeyCode::Esc).await.unwrap();
    assert_eq!(app.tasks.len(), 2, "the handoffs report hides beta, which has none");
    assert_eq!(*app.task_current().unwrap().uuid(), selected);
    while app.project_report != "next" {
      app.handle_input(KeyCode::Char('R')).await.unwrap();
    }
    assert_eq!(app.tasks.len(), 3);
    assert_eq!(*app.task_current().unwrap().uuid(), selected);
    app.current_selection = 0;
    let header_uuid = *app.task_current().unwrap().uuid();
    app.handle_input(KeyCode::Ctrl('o')).await.unwrap();
    assert_eq!(app.tasks.len(), 2);
    app.handle_input(KeyCode::Ctrl('o')).await.unwrap();
    assert_eq!(app.tasks.len(), 3);
    assert_eq!(*app.task_current().unwrap().uuid(), header_uuid);
  }

  async fn test_next_queue_inside_zoom() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.report = "myprojects".into();
    let mut header = app.tasks[0].clone();
    header.set_project(Some("alpha"));
    header.set_tags(Some(vec!["view".to_string()]));
    header.uda_mut().insert("view_key".into(), UDAValue::Str("standing:alpha".into()));
    let mut blocked = app.tasks[1].clone();
    blocked.set_project(Some("alpha"));
    blocked.set_tags(Some(vec!["work".to_string(), "BLOCKED".to_string()]));
    blocked.uda_mut().insert("view_rank".into(), UDAValue::U64(10));
    let mut prerequisite = app.tasks[2].clone();
    prerequisite.set_project(Some("alpha"));
    prerequisite.set_tags(Some(vec!["work".to_string()]));
    prerequisite.uda_mut().insert("view_rank".into(), UDAValue::U64(30));
    blocked.set_depends::<_, Uuid>(Some(std::iter::once(*prerequisite.uuid())));
    let mut ranked = prerequisite.clone();
    *ranked.uuid_mut() = Uuid::new_v4();
    ranked.uda_mut().insert("view_rank".into(), UDAValue::U64(20));
    let mut other = prerequisite.clone();
    *other.uuid_mut() = Uuid::new_v4();
    other.set_project(Some("beta"));
    let expected = vec![*header.uuid(), *ranked.uuid(), *prerequisite.uuid(), *blocked.uuid()];
    app.project_input = vec![header, blocked, prerequisite, ranked, other];
    app.tasks = crate::project_tree::arrange(app.project_input.clone(), &app.project_options);
    app.current_selection = app.task_index_by_uuid(expected[0]).unwrap();
    app.handle_input(KeyCode::Ctrl('o')).await.unwrap();
    for _ in 0..app.config.uda_project_reports.len() {
      app.handle_input(KeyCode::Char('R')).await.unwrap();
    }
    assert_eq!(app.project_report, "next", "R wraps around to the first report");
    assert_eq!(app.tasks.iter().map(|task| *task.uuid()).collect::<Vec<_>>(), expected);
    let rows = crate::project_tree::presentation(&app.tasks, &app.project_input);
    assert_eq!(rows[3].state, "blocked");
  }

  async fn test_project_controls_and_columns() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.report = "myprojects".into();
    app.task_report_info_show = false;
    let mut header = app.tasks[0].clone();
    header.set_project(Some("ai-maintenance"));
    header.set_tags(Some(vec!["view".to_string()]));
    header.uda_mut().insert("view_key".into(), UDAValue::Str("standing:ai".into()));
    let mut child = app.tasks[1].clone();
    child.set_project(Some("admin"));
    child.set_tags(Some(vec!["piotr".to_string()]));
    child.uda_mut().insert("view_project".into(), UDAValue::Str("ai-maintenance".into()));
    child.uda_mut().insert("kind".into(), UDAValue::Str("slack".into()));
    let child_uuid = *child.uuid();
    let mut work = app.tasks[2].clone();
    work.set_project(Some("ai-maintenance"));
    work.set_tags(Some(vec!["work".to_string()]));
    work.uda_mut().insert("linear_issue_id".into(), UDAValue::Str("DEVOPS-123".into()));
    work.uda_mut().insert("linear_status".into(), UDAValue::Str("Backlog".into()));
    app.project_input = vec![child, work, header];
    let original = format!("{:?}", app.project_input);
    app.tasks = crate::project_tree::arrange(app.project_input.clone(), &app.project_options);
    app.current_selection = app.task_index_by_uuid(child_uuid).unwrap();
    let (rows, labels, columns) = app.get_task_report();
    assert!(!columns.iter().any(|column| column == "tags"));
    assert!(labels.contains(&"Type".to_string()));
    assert!(labels.contains(&"State".to_string()));
    let lin = labels.iter().position(|label| label == "Lin").unwrap();
    let status = labels.iter().position(|label| label == "Status").unwrap();
    assert_eq!(columns[status], "linear_status");
    assert!(rows.iter().any(|row| row[lin] == "DEVOPS-123" && row[status] == "Backlog"));
    let project = columns.iter().position(|column| column == "project").unwrap();
    assert_eq!(rows[0][project], "ai-maintenance");
    assert!(rows.iter().skip(1).all(|row| row[project].is_empty()));
    let action = labels.iter().position(|label| label == "Action").unwrap();
    assert_eq!(rows[0][action], "brief", "s on a header opens its brief");
    assert!(rows.iter().any(|row| row[lin] == "DEVOPS-123" && row[action] == "spawn"));
    assert!(rows.iter().any(|row| row[action] == "slack"), "a handoff shows its kind");
    assert!(!labels.contains(&"Mapping".to_string()));
    for _ in 0..app.config.uda_project_reports.len() {
      app.handle_input(KeyCode::Char('R')).await.unwrap();
      assert_eq!(
        *app.task_current().unwrap().uuid(),
        child_uuid,
        "selection drift on {}",
        app.project_report
      );
      assert_eq!(format!("{:?}", app.project_input), original, "report mutated source tasks");
      assert_ne!(app.mode, Mode::Tasks(Action::Error));
      match app.project_report.as_str() {
        "todo" | "handoffs" => assert_eq!(app.tasks.len(), 2, "{} hides the Backlog issue", app.project_report),
        _ => assert_eq!(app.tasks.len(), 3, "{} keeps every row", app.project_report),
      }
    }
    assert_eq!(app.project_report, "next");
    assert!(!app.project_control(KeyCode::Char('1')), "number keys reach the shortcuts");

    app
      .config
      .uda_legends
      .insert("default".into(), "0 jump  1 open  7 backlog  b brief".into());
    app
      .config
      .uda_legends
      .insert("handoffs".into(), "0 jump | 3 brief | 6 ack+comment".into());
    for width in [80, 120, 250] {
      for height in [8, 15] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let screen = (0..height)
          .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect::<String>())
          .collect::<Vec<_>>()
          .join("\n");
        let legend = app.shortcut_legend(width);
        let footer = screen.lines().last().unwrap().trim_end();
        assert_eq!(footer, legend, "footer clipped at {width}x{height}: {screen}");
        assert!(footer.starts_with("R report: next  s act"), "{footer}");
        assert!(!footer.contains("Tasks") && !footer.contains("Timesheet"));
        let valid_items = [
          "R report: next",
          "s act",
          "b brief",
          "S sync",
          "S handoff",
          "x ack",
          "^O zoom",
          "O collapse",
          "/ filter",
          "0 jump",
          "3 brief",
          "6 ack+comment",
          "[/] views",
          "? help",
        ];
        assert!(footer.split("  ").all(|item| valid_items.contains(&item)), "partial item: {footer}");
        assert!(!legend.contains('\n'));
        assert!(legend.width() <= usize::from(width));
        if width == 250 {
          assert_eq!(
            footer,
            "R report: next  s act  b brief  S handoff  x ack  ^O zoom  O collapse  / filter  [/] views  ? help  0 jump  3 brief  6 ack+comment",
            "a handoff row lists the handoffs digits"
          );
        }
      }
    }
    app.current_selection = app.tasks.iter().position(|task| !has_tag(task, "piotr") && !is_overview(task)).unwrap();
    assert!(
      app.shortcut_legend(250).contains("0 jump  1 open  7 backlog"),
      "other rows list the default digits"
    );
    app.report = "next".into();
    let (_, _, columns) = app.get_task_report();
    assert!(!columns.iter().any(|column| column == "view_kind"));
    assert!(!app.project_control(KeyCode::Char('1')), "Tasks retains configured shortcuts");
  }

  async fn test_project_tab_async_state() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    let output = app.export_command().output().unwrap();
    app.current_selection = 1;
    let selected = *app.task_current().unwrap().uuid();
    app.marked = app.tasks.iter().take(2).map(|task| *task.uuid()).collect();
    app.task_table_state.multiple_selection();
    let marked = app.marked.clone();
    let (jobs, _queue) = std::sync::mpsc::channel();
    let (_sender, results) = tokio::sync::mpsc::unbounded_channel();
    app.worker = Some(Worker { jobs, results });
    app.handle_input(app.keyconfig.next_tab).await.unwrap();
    app.handle_input(app.keyconfig.previous_tab).await.unwrap();
    assert!(app.tasks.is_empty());
    assert_eq!(app.tab_marks_pending.as_ref(), Some(&marked));
    assert_eq!(app.current_selection_uuid, Some(selected));
    let seq = app.export_in_flight.unwrap();
    assert!(app.apply_job_result(JobResult::Export {
      seq,
      desc: "restored Tasks".into(),
      output: Ok(output.clone())
    }));
    assert_eq!(app.marked, marked);
    assert!(matches!(app.task_table_state.mode(), TableMode::MultipleSelection));
    assert_eq!(*app.task_current().unwrap().uuid(), selected);

    // A late Undo in the previous tab cannot replace this tab's cursor.
    app.current_selection_uuid = Some(selected);
    let mut undo = output.clone();
    undo.stdout = Uuid::nil().to_string().into_bytes();
    app.apply_job_result(JobResult::Write {
      seq: 0,
      label: "Undo",
      report_errors: true,
      select: Select::UndoneTask,
      output: Ok(undo),
    });
    assert_eq!(app.current_selection_uuid, Some(selected));

    app.tab_marks_pending = Some(marked);
    app.handle_input(KeyCode::Esc).await.unwrap();
    assert!(app.tab_marks_pending.is_none());
    assert!(app.marked.is_empty());

    app.report = "myprojects".into();
    app.tasks.clear();
    app.project_input.clear();
    app.current_selection_uuid = Some(selected);
    assert!(app.project_control(KeyCode::Char('R')));
    assert_eq!(
      app.current_selection_uuid,
      Some(selected),
      "report change while loading lost the saved UUID"
    );

    app.apply_export("fixture", &output);
    let hidden = *app.tasks[0].uuid();
    app.queue_write(
      TaskWrite::new("Done", true, Select::Nothing, (std::process::Command::new("task"), None)),
      &[hidden],
    );
    assert!(!app.project_input.iter().any(|task| *task.uuid() == hidden));
    let mut invalid = output;
    invalid.stdout = b"invalid export".to_vec();
    app.apply_job_result(JobResult::Export {
      seq: app.job_seq + 1,
      desc: "failed refresh".into(),
      output: Ok(invalid),
    });
    app.project_control(KeyCode::Char('R'));
    assert!(
      !app.tasks.iter().any(|task| *task.uuid() == hidden),
      "report change resurrected a removed row after export failure"
    );
  }

  async fn test_project_overview_actions_are_guarded() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    let (jobs, queue) = std::sync::mpsc::channel();
    let (_sender, results) = tokio::sync::mpsc::unbounded_channel();
    app.worker = Some(Worker { jobs, results });
    app.tasks.truncate(2);
    app.tasks[0].set_tags(Some(vec!["view".to_string(), "piotr".to_string()]));
    app.tasks[1].set_tags(Some(vec!["work".to_string(), "view".to_string()]));
    app.tasks[1].uda_mut().insert("view_key".into(), UDAValue::Str("issue:source-id".into()));
    let header = *app.tasks[0].uuid();
    for report in ["myprojects", "next"] {
      app.report = report.into();
      for prompts in [true, false] {
        app.config.uda_task_report_prompt_on_done = prompts;
        app.config.uda_task_report_prompt_on_delete = prompts;
        for key in [app.keyconfig.done, app.keyconfig.delete, app.keyconfig.start_stop] {
          app.mode = Mode::Tasks(Action::Report);
          app.current_selection = 0;
          app.handle_input(key).await.unwrap();
          if report == "myprojects" && key == app.keyconfig.start_stop {
            // s on a header opens its brief instead of refusing.
            assert_eq!(app.mode, Mode::Tasks(Action::Report));
            let (_, Job::Write(write)) = queue.try_recv().unwrap() else {
              panic!("expected the header's brief")
            };
            assert_eq!(write.label, "Brief");
            assert!(write.cmd.get_args().any(|arg| arg == header.to_string().as_str()));
            // Only the refresh that follows any handled key may be queued.
            while let Ok((_, job)) = queue.try_recv() {
              assert!(!matches!(job, Job::Write(_)), "s on a header queued a task write");
            }
            continue;
          }
          assert_eq!(app.mode, Mode::Tasks(Action::Error));
          assert!(app.error.as_ref().unwrap().contains("overview"));
          assert!(queue.try_recv().is_err(), "overview action queued a job");
          assert_eq!(*app.tasks[0].uuid(), header);
        }
      }
    }
    // A marked overview rejects the whole action rather than acting on a
    // surprising subset of the selection.
    app.marked = app.tasks.iter().map(|t| *t.uuid()).collect();
    app.task_table_state.multiple_selection();
    app.update_task_table_state();
    assert!(app.task_done().is_err());
    assert!(app.task_delete().is_err());
    assert!(app.task_start_stop().is_err());
    assert!(queue.try_recv().is_err());

    // Ordinary children retain the original start, stop and completion paths.
    app.marked.clear();
    app.task_table_state.single_selection();
    app.current_selection = 1;
    let child = *app.tasks[1].uuid();
    for (active, action) in [(false, "start"), (true, "stop")] {
      app.tasks[1].set_start(if active { Some(chrono::Utc::now().naive_utc()) } else { None });
      app.task_start_stop().unwrap();
      let (_, Job::Write(write)) = queue.try_recv().unwrap() else {
        panic!("expected child start/stop")
      };
      assert!(write.cmd.get_args().any(|arg| arg == action));
      assert!(write.cmd.get_args().any(|arg| arg == format!("uuid:{child}").as_str()));
    }
    app.task_done().unwrap();
    let (_, Job::Write(write)) = queue.try_recv().unwrap() else {
      panic!("expected child completion")
    };
    assert!(write.cmd.get_args().any(|arg| arg == "done"));
    assert!(write.cmd.get_args().any(|arg| arg == format!("uuid:{child}").as_str()));
    assert!(app.task_by_uuid(header).is_some());
  }

  async fn test_project_start_uses_existing_shortcuts() {
    use task_hookrs::annotation::Annotation;

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    let (jobs, queue) = std::sync::mpsc::channel();
    let (_sender, results) = tokio::sync::mpsc::unbounded_channel();
    app.worker = Some(Worker { jobs, results });
    app.tasks.truncate(1);
    app.current_selection = 0;
    app.config.uda_shortcuts_background = vec![0, 1, 4];
    for slot in [0, 1, 4] {
      app.config.uda_shortcuts[slot] = format!("project-shortcut-{slot}");
    }
    let uuid = *app.tasks[0].uuid();
    for (report, tag, key, linked, recorded, active, expected, label) in [
      ("myprojects", "work", "", true, false, false, Some(4), "spawn"),
      ("myprojects", "work", "", true, true, true, None, "stop"),
      ("myprojects", "work", "", true, true, false, Some(4), "spawn"),
      ("myprojects", "work", "", true, false, true, None, "stop"),
      ("myprojects", "piotr", "", true, true, true, None, "stop"),
      ("myprojects", "view", "issue:source-id", false, false, false, Some(1), "open"),
      ("myprojects", "view", "ask:source-id", false, false, false, Some(1), "review"),
      ("myprojects", "view", "issue:source-id", true, true, true, None, "stop"),
      ("myprojects", "view", "ask:source-id", true, true, true, None, "stop"),
      ("myprojects", "work", "", false, false, false, None, "start"),
      ("next", "work", "", true, true, true, None, "stop"),
    ] {
      app.report = report.into();
      app.mode = Mode::Tasks(Action::Report);
      let task = &mut app.tasks[0];
      task.set_tags(Some(vec![tag.to_string()]));
      task.uda_mut().clear();
      if linked {
        task.uda_mut().insert("linear_issue_id".into(), UDAValue::Str("DEVOPS-123".into()));
      }
      if !key.is_empty() {
        task.uda_mut().insert("view_key".into(), UDAValue::Str(key.into()));
      }
      task.set_start(if active { Some(chrono::Utc::now().naive_utc()) } else { None });
      task.set_annotations::<_, Annotation>(Some(if recorded {
        vec![Annotation::new(task.entry().clone(), "tmux session test-worker".into())]
      } else {
        vec![]
      }));
      let before = task.clone();
      assert_eq!(crate::project_tree::action(&before), label, "{report} {tag} {key}");
      app.handle_input(app.keyconfig.start_stop).await.unwrap();
      let writes: Vec<_> = queue
        .try_iter()
        .filter_map(|(_, job)| if let Job::Write(write) = job { Some(write) } else { None })
        .collect();
      assert_eq!(writes.len(), 1, "{report} {tag} {key}");
      let write = &writes[0];
      let args: Vec<_> = write.cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
      if let Some(slot) = expected {
        assert_eq!(write.label, "Shortcut");
        assert_eq!(write.cmd.get_program(), format!("project-shortcut-{slot}").as_str());
        assert_eq!(args, vec![uuid.to_string()]);
        assert!(
          write
            .cmd
            .get_envs()
            .any(|(key, value)| key == "TASKWARRIOR_TUI_REPORT" && value == Some(OsStr::new("myprojects")))
        );
      } else {
        assert_eq!(write.label, "Start/stop");
        assert!(args.contains(&if active { "stop".into() } else { "start".into() }));
        assert!(args.contains(&format!("uuid:{uuid}")));
      }
      assert_eq!(app.tasks[0].start(), before.start());
      assert_eq!(app.tasks[0].status(), before.status());
      assert!(app.hidden_tasks.is_empty());
    }
    // Number keys in Projects run the configured shortcut for the selected row.
    app.report = "myprojects".into();
    app.mode = Mode::Tasks(Action::Report);
    app.handle_input(KeyCode::Char('4')).await.unwrap();
    let writes: Vec<_> = queue
      .try_iter()
      .filter_map(|(_, job)| if let Job::Write(write) = job { Some(write) } else { None })
      .collect();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].cmd.get_program(), "project-shortcut-4");
    assert!(
      writes[0]
        .cmd
        .get_envs()
        .any(|(key, value)| key == "TASKWARRIOR_TUI_REPORT" && value == Some(OsStr::new("myprojects")))
    );

    // Empty configuration uses the normal shortcut error; it never falls
    // through to start or spawns a substitute after a failed jump.
    app.report = "myprojects".into();
    app.config.uda_shortcuts[0].clear();
    app.tasks[0].set_start(None::<chrono::NaiveDateTime>);
    add_tag(&mut app.tasks[0], "ACTIVE".into());
    app.mode = Mode::Tasks(Action::Report);
    app.handle_input(app.keyconfig.start_stop).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::Error));
    assert!(app.error.as_ref().unwrap().contains("empty shortcut"));
    assert!(queue.try_recv().is_err());

    app.tasks.push(app.tasks[0].clone());
    *app.tasks[1].uuid_mut() = Uuid::new_v4();
    app.marked = app.tasks.iter().map(|task| *task.uuid()).collect();
    app.task_table_state.multiple_selection();
    app.update_task_table_state();
    app.mode = Mode::Tasks(Action::Report);
    app.handle_input(app.keyconfig.start_stop).await.unwrap();
    assert!(app.error.as_ref().unwrap().contains("Select one task"));
    assert!(queue.try_recv().is_err());
  }

  async fn test_project_jump_marker() {
    use std::os::unix::process::ExitStatusExt;

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.report = "myprojects".into();
    app.project_input.clear();
    app.project_zoom = None;
    app.project_collapsed = false;
    app.project_options = crate::project_tree::ViewOptions::default();
    let [header, first, second, third] = [1u128, 2, 3, 4].map(Uuid::from_u128);
    let export = |ranks: [u32; 3]| {
      std::process::Output {
      status: std::process::ExitStatus::from_raw(0),
      stdout: format!(
        r#"[
          {{"uuid":"{header}","id":1,"status":"pending","entry":"20200101T000000Z","description":"ci","project":"ci","tags":["view"],"view_kind":"project","view_key":"standing:ci"}},
          {{"uuid":"{first}","id":2,"status":"pending","entry":"20200101T000000Z","description":"first","project":"ci","view_rank":{}}},
          {{"uuid":"{second}","id":3,"status":"pending","entry":"20200101T000000Z","description":"second","project":"ci","view_rank":{}}},
          {{"uuid":"{third}","id":4,"status":"pending","entry":"20200101T000000Z","description":"third","project":"ci","view_rank":{}}}
        ]"#,
        ranks[0], ranks[1], ranks[2]
      )
      .into_bytes(),
      stderr: vec![],
    }
    };
    let draw = |app: &mut TaskwarriorTui| {
      let mut terminal = Terminal::new(TestBackend::new(120, 12)).unwrap();
      terminal.draw(|f| app.draw(f)).unwrap();
      buffer_view(terminal.backend().buffer())
    };

    app.apply_export("first load", &export([10, 20, 30]));
    assert!(app.project_jumped.is_empty(), "the first export has nothing to compare");
    app.current_selection = 0;
    assert!(!draw(&mut app).contains("moved up"));

    app.apply_export("third moves up", &export([10, 20, 5]));
    assert_eq!(app.project_jumped, HashSet::from([third]));
    let row = app.tasks.iter().position(|task| *task.uuid() == third).unwrap();
    let (rows, _, _) = app.get_task_report();
    assert!(rows[row][3].starts_with("↑ "), "no marker on the moved step: {:?}", rows[row]);
    let view = draw(&mut app);
    assert!(view.contains("↑1 moved up"), "{view}");

    // The marker survives refreshes until the cursor lands on the row.
    app.apply_export("refresh", &export([10, 20, 5]));
    assert_eq!(app.project_jumped, HashSet::from([third]));
    app.current_selection = row;
    let view = draw(&mut app);
    assert!(app.project_jumped.is_empty());
    assert!(!view.contains("moved up"), "{view}");

    // A step that falls back marks no one.
    app.apply_export("first falls back", &export([40, 20, 5]));
    assert!(app.project_jumped.is_empty());
  }

  async fn test_project_selection_survives_refresh_and_id_changes() {
    use std::os::unix::process::ExitStatusExt;

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    let (jobs, queue) = std::sync::mpsc::channel();
    let (_sender, results) = tokio::sync::mpsc::unbounded_channel();
    app.worker = Some(Worker { jobs, results });
    app.report = "myprojects".into();
    app.tasks.truncate(6);
    app.current_selection = 5;
    app.current_selection_uuid = None;
    app.current_selection_id = None;
    let selected = *app.tasks[5].uuid();
    let header = *app.tasks[0].uuid();
    let other = *app.tasks[1].uuid();
    let output = std::process::Output {
      status: std::process::ExitStatus::from_raw(0),
      stdout: format!(
        r#"[
          {{"uuid":"{header}","id":1,"status":"pending","entry":"20200101T000000Z","description":"overview","project":"ci","tags":["view"]}},
          {{"uuid":"{selected}","id":99,"status":"pending","entry":"20200101T000000Z","description":"selected","project":"ci"}},
          {{"uuid":"{other}","id":2,"status":"pending","entry":"20200101T000000Z","description":"other","project":"other"}}
        ]"#
      )
      .into_bytes(),
      stderr: vec![],
    };
    let original = app.tasks.clone();
    for multiple in [false, true] {
      app.tasks = original.clone();
      app.current_selection = 5;
      app.current_selection_uuid = None;
      app.current_selection_id = None;
      // A configured shortcut may disable follow-on-modify. Project refreshes
      // still keep the selected UUID, including the cursor in a marked list.
      app.selection_follow = false;
      if multiple {
        app.marked = [selected, other].into_iter().collect();
        app.task_table_state.multiple_selection();
        app.update_task_table_state();
      }
      app.apply_job_result(JobResult::Export {
        seq: 1,
        desc: "test export".into(),
        output: Ok(output.clone()),
      });
      assert_eq!(app.current_selection, 1);
      assert_eq!(*app.task_current().unwrap().uuid(), selected);
      assert_eq!(app.task_current().unwrap().id(), Some(99));
      if multiple {
        assert_eq!(
          app.selected_task_uuids().into_iter().collect::<HashSet<_>>(),
          HashSet::from([selected, other])
        );
      }
    }
    app.marked.clear();
    app.task_table_state.single_selection();
    let (rows, _, columns) = app.get_task_report();
    let description = columns.iter().position(|column| column == "description").unwrap();
    let state = columns.iter().position(|column| column == "view_state").unwrap();
    let selected_row = rows.iter().find(|row| row[description].contains("↳ selected")).unwrap();
    assert_eq!(selected_row[state], "ready");
    app.task_done().unwrap();
    let (_, Job::Write(write)) = queue.try_recv().unwrap() else {
      panic!("expected selected completion")
    };
    let args: Vec<_> = write.cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
    assert!(args.contains(&"99".to_string()));
    assert!(args.contains(&format!("uuid:{selected}")));
    assert!(!args.contains(&format!("uuid:{other}")));
  }

  async fn test_project_report_preserves_configured_filter() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.report = "myprojects".into();
    let filter = "status:pending -WAITING -linear_triage ( +view or ( +work -gordon -piotr -private -backlog linear_issue_id.any: ) )";
    app.filter.update(filter, filter.len(), &mut app.changes);
    let command = app.export_command();
    let args: Vec<_> = command.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
    assert!(args.contains(&format!(
      "rc.report.myprojects.filter=( {filter} ) or ( status:pending +piotr -linear_triage )"
    )));
    assert_eq!(args.iter().filter(|arg| arg.starts_with("rc.report.myprojects.filter=")).count(), 1);
  }

  async fn test_brief_key_toggles_floater_for_selected_task() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    let (jobs, queue) = std::sync::mpsc::channel();
    let (_results_sender, results) = tokio::sync::mpsc::unbounded_channel();
    app.worker = Some(Worker { jobs, results });
    app.current_selection = 0;
    app.handoff_selected_row_y = Some((0, 12));
    let uuid = *app.tasks[0].uuid();

    // Project headers and both child kinds request the stable right-side pane;
    // the same rows in other reports keep the original helper contract.
    for (report, tag) in [
      ("next", "work"),
      ("handoffs", "piotr"),
      ("myprojects", "view"),
      ("myprojects", "work"),
      ("myprojects", "piotr"),
    ] {
      app.report = report.into();
      app.tasks[0].set_tags(Some(vec![tag.to_string()]));

      app.handle_input(KeyCode::Char('b')).await.unwrap();

      assert_eq!(app.current_selection, 0);
      let (_, Job::Write(write)) = queue.try_recv().unwrap() else {
        panic!("expected brief toggle write for {report} {tag}")
      };
      assert_eq!(write.label, "Brief");
      assert_eq!(
        write.cmd.get_program().to_string_lossy(),
        dirs::home_dir()
          .unwrap()
          .join("dev/dotfiles/scripts/__handoff_floater.sh")
          .to_string_lossy()
      );
      let mut expected = vec![
        "toggle".to_string(),
        uuid.to_string(),
        std::env::var("TMUX_PANE").unwrap_or_default(),
        "12".to_string(),
      ];
      if report == "myprojects" {
        expected.extend(["--layout".to_string(), "project".to_string()]);
      }
      assert_eq!(
        write.cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>(),
        expected
      );
      assert!(queue.try_recv().is_err());
    }

    app.tasks.clear();
    app.handle_input(KeyCode::Char('b')).await.unwrap();
    assert!(queue.try_recv().is_err());
  }

  async fn test_tab_focuses_the_brief_pane() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    let (jobs, queue) = std::sync::mpsc::channel();
    let (_results_sender, results) = tokio::sync::mpsc::unbounded_channel();
    app.worker = Some(Worker { jobs, results });
    app.current_selection = 1;
    let uuid = *app.tasks[1].uuid();
    let pane = std::env::var("TMUX_PANE").unwrap_or_default();
    let focus_args = |queue: &std::sync::mpsc::Receiver<(u64, Job)>| {
      let (_, Job::Write(write)) = queue.try_recv().unwrap() else {
        panic!("expected brief focus write")
      };
      assert_eq!(write.label, "Brief");
      assert!(
        write
          .cmd
          .get_program()
          .to_string_lossy()
          .ends_with("/dev/dotfiles/scripts/__handoff_floater.sh")
      );
      write.cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>()
    };

    app.handle_input(KeyCode::Tab).await.unwrap();
    assert_eq!(focus_args(&queue), vec!["focus".to_string(), uuid.to_string(), pane.clone()]);
    // Tab leaves the selection and the mode alone; it only moves the keyboard.
    assert_eq!(app.current_selection, 1);
    assert_eq!(app.mode, Mode::Tasks(Action::Report));
    assert!(queue.try_recv().is_err());

    // An empty list can still hand focus to an open brief.
    app.tasks.clear();
    app.handle_input(KeyCode::Tab).await.unwrap();
    assert_eq!(focus_args(&queue), vec!["focus".to_string(), String::new(), pane]);
    assert!(queue.try_recv().is_err());
  }

  async fn test_selection_signal_and_handoff_navigation() {
    let dir = std::env::temp_dir().join(format!("taskwarrior-tui-selection-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.selection_publisher = crate::selection_publisher::SelectionPublisher::new(Some(&dir), Some("%987"));
    assert!(app.tasks.len() >= 2);
    let signal = dir.join("taskwarrior-tui/selected-987");
    let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
    let mut draw = |app: &mut TaskwarriorTui| {
      terminal.draw(|f| app.draw(f)).unwrap();
      let (selected, y) = app.handoff_selected_row_y.unwrap();
      assert_eq!(selected, app.current_selection);
      y
    };
    app.current_selection = 0;
    let first = *app.tasks[0].uuid();
    app.update_task_table_state();
    // The brief pane follows the drawn row, so nothing is published before a draw.
    assert!(!signal.exists());
    let first_y = draw(&mut app);
    assert_eq!(std::fs::read_to_string(&signal).unwrap(), format!("{first} {first_y}\n"));
    app.handle_input(app.keyconfig.down).await.unwrap();
    let second = *app.tasks[app.current_selection].uuid();
    assert_ne!(first, second);
    let second_y = draw(&mut app);
    assert_eq!(second_y, first_y + 1);
    assert_eq!(std::fs::read_to_string(&signal).unwrap(), format!("{second} {second_y}\n"));
    // The same task moved to another row: the signal carries the new row.
    app.current_selection_uuid = Some(second);
    app.tasks.swap(0, app.current_selection);
    app.selection_fix();
    app.update_task_table_state();
    let moved_y = draw(&mut app);
    assert_eq!(moved_y, first_y);
    assert_eq!(std::fs::read_to_string(&signal).unwrap(), format!("{second} {moved_y}\n"));
    app.tasks[app.current_selection]
      .tags_mut()
      .as_mut()
      .map(|tags| tags.retain(|tag| tag != "piotr"));
    assert!(app.handoff_navigation_command().is_none());
    add_tag(&mut app.tasks[app.current_selection], "piotr".to_string());
    let command = app.handoff_navigation_command().unwrap();
    assert!(
      command
        .get_program()
        .to_string_lossy()
        .ends_with("/dev/dotfiles/scripts/__handoff_navigate.sh")
    );
    assert_eq!(
      command.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>(),
      vec![second.to_string()]
    );
    app.tasks.clear();
    app.update_task_table_state();
    terminal.draw(|f| app.draw(f)).unwrap();
    assert!(!signal.exists());
    std::fs::remove_dir_all(dir).unwrap();
  }

  async fn test_answer_keeps_the_terminal_and_sends_only_current_task() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("taskwarrior-tui-answer-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("answer helper.sh");
    let log = dir.join("argv.log");
    std::fs::write(
      &script,
      format!(
        "#!/bin/sh\nif read -r value; then exit 2; fi\nsleep 1\nprintf '%s\\n' \"$TASKWARRIOR_TUI_REPORT\" \"$TASKWARRIOR_TUI_VIEW_VERSION\" \"$#\" \"$1\" \"$2\" > '{}'\n",
        log.display()
      ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.worker = Some(Worker::spawn());
    app.config.uda_answer_command.clear();
    app.handle_input(KeyCode::Ctrl('a')).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::Error));
    assert_eq!(
      app.error.as_deref(),
      Some("Configure uda.taskwarrior-tui.answer.command with a valid command first.")
    );
    app.mode = Mode::Tasks(Action::Report);
    app.error = None;
    app.config.uda_answer_command = format!("'{}' 'fixed argument'", script.display());
    let uuid = *app.task_current().unwrap().uuid();
    let other = app.tasks.iter().find(|task| task.uuid() != &uuid).unwrap().uuid();
    app.marked.insert(*other);
    let args = app
      .answer_command()
      .unwrap()
      .get_args()
      .map(|arg| arg.to_string_lossy().into_owned())
      .collect::<Vec<_>>();
    assert_eq!(args, vec!["fixed argument".to_string(), uuid.to_string()]);

    let start = Instant::now();
    app.handle_input(KeyCode::Ctrl('a')).await.unwrap();
    assert!(start.elapsed() < Duration::from_millis(500), "Answer action blocked the UI");
    assert_eq!(app.mode, Mode::Tasks(Action::Report));
    assert_eq!(app.task_current().unwrap().uuid(), &uuid);
    app.wait_for_writes();
    assert!(app.error.is_none(), "{:?}", app.error);
    assert_eq!(std::fs::read_to_string(&log).unwrap(), format!("next\n4\n2\nfixed argument\n{uuid}\n"));

    app.tasks.clear();
    app.handle_input(KeyCode::Ctrl('a')).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::Error));
    assert_eq!(app.error.as_deref(), Some("Select a task to ask about."));
    std::fs::remove_dir_all(dir).unwrap();
  }

  async fn test_gordon_keeps_the_terminal_and_sends_only_current_task() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("taskwarrior-tui-gordon-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("gordon helper.sh");
    let log = dir.join("argv.log");
    std::fs::write(
      &script,
      format!(
        "#!/bin/sh\nif read -r value; then exit 2; fi\nsleep 1\nprintf '%s\\n' \"$TASKWARRIOR_TUI_REPORT\" \"$#\" \"$1\" \"$2\" > '{}'\n",
        log.display()
      ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.worker = Some(Worker::spawn());
    assert!(app.gordon_command().is_err());
    app.config.uda_gordon_command = format!("'{}' 'fixed argument'", script.display());
    let uuid = *app.task_current().unwrap().uuid();
    let other = app.tasks.iter().find(|task| task.uuid() != &uuid).unwrap().uuid();
    app.marked.insert(*other);
    let args = app
      .gordon_command()
      .unwrap()
      .get_args()
      .map(|arg| arg.to_string_lossy().into_owned())
      .collect::<Vec<_>>();
    assert_eq!(args, vec!["fixed argument".to_string(), uuid.to_string()]);

    let start = Instant::now();
    app.handle_input(KeyCode::Ctrl('g')).await.unwrap();
    assert!(start.elapsed() < Duration::from_millis(500), "Gordon action blocked the UI");
    assert_eq!(app.mode, Mode::Tasks(Action::Report));
    assert_eq!(app.task_current().unwrap().uuid(), &uuid);
    app.wait_for_writes();
    assert!(app.error.is_none(), "{:?}", app.error);
    assert_eq!(std::fs::read_to_string(&log).unwrap(), format!("next\n2\nfixed argument\n{uuid}\n"));

    app.tasks.clear();
    assert!(app.gordon_command().is_err());
    std::fs::remove_dir_all(&dir).unwrap();
  }

  async fn test_task_style_keyword_color() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    let keyword_style = Style::default()
      .fg(Color::Indexed(4))
      .bg(Color::Indexed(3))
      .add_modifier(Modifier::ITALIC);
    app.config.color_keywords = vec![("urgent".to_string(), keyword_style)];

    let mut task = app.task_by_id(1).unwrap();
    *task.description_mut() = "urgent task".to_string();
    assert_eq!(app.style_for_task(&task), keyword_style);

    *task.description_mut() = "ordinary task".to_string();
    assert_eq!(app.style_for_task(&task), Style::default());
  }

  async fn test_task_style_uda_color_with_spaces_in_value() {
    let app = TaskwarriorTui::new("next", false).await.unwrap();
    let mut task = app.task_by_id(1).unwrap();

    task.uda_mut().insert("jirastatus".to_string(), UDAValue::Str("In Review".to_string()));
    assert_eq!(app.style_for_task(&task), Config::get_tcolor("black on bright cyan"));

    task.uda_mut().insert("jirastatus".to_string(), UDAValue::Str("To Do".to_string()));
    assert_eq!(app.style_for_task(&task), Config::get_tcolor("bright white"));
  }

  async fn test_task_report_alternate_style() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());

    let alternate_style = Style::default()
      .fg(Color::Indexed(5))
      .bg(Color::Indexed(2))
      .add_modifier(Modifier::ITALIC);
    app.config.color.insert("color.alternate".to_string(), alternate_style);
    let task = app.task_by_id(1).unwrap();

    let default_style = app.task_report_row_style(0, &task);
    let odd_row_style = app.task_report_row_style(1, &task);

    assert_eq!(default_style, Style::default());
    assert_eq!(odd_row_style, alternate_style);

    app.config.uda_task_report_use_alternate_style = false;
    let disabled_style = app.task_report_row_style(1, &task);

    assert_eq!(disabled_style, Style::default());
  }

  async fn test_task_details_are_cached_for_selected_task() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    assert!(app.update_task_details().await.is_ok());

    let task_uuid = *app.tasks[app.current_selection].uuid();
    let task_modified = app.tasks[app.current_selection].modified().cloned();
    assert!(app.task_details.contains_key(&task_uuid));

    app.task_details.insert(task_uuid, "sentinel".to_string());
    app.task_details_modified.insert(task_uuid, task_modified.clone());
    assert!(app.update_task_details().await.is_ok());
    assert_eq!(app.task_details.get(&task_uuid).map(String::as_str), Some("sentinel"));

    app.task_details_modified.insert(
      task_uuid,
      match task_modified {
        Some(_) => None,
        None => Some(Local::now().naive_utc().into()),
      },
    );
    assert!(app.update_task_details().await.is_ok());
    assert_ne!(app.task_details.get(&task_uuid).map(String::as_str), Some("sentinel"));

    app.task_details.insert(task_uuid, "sentinel".to_string());
    app
      .task_details_modified
      .insert(task_uuid, app.tasks[app.current_selection].modified().cloned());
    app.terminal_width = app.terminal_width.saturating_add(10);
    assert!(app.update_task_details().await.is_ok());
    assert_ne!(app.task_details.get(&task_uuid).map(String::as_str), Some("sentinel"));
  }

  async fn test_context_menu_enter_closes_menu() {
    reset_test_context();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());

    app.handle_input(app.keyconfig.context_menu).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));

    let finance_index = app
      .contexts
      .filtered_indices()
      .iter()
      .position(|&ri| app.contexts.rows[ri].name == "finance")
      .unwrap();
    app.contexts.table_state.select(Some(finance_index));

    app.handle_input(KeyCode::Char('\n')).await.unwrap();

    assert_eq!(app.mode, Mode::Tasks(Action::Report));
    assert_eq!(app.current_context_filter, "+finance -private");
  }

  async fn test_context_menu_enter_can_stay_open() {
    reset_test_context();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    app.config.uda_context_menu_close_on_select = false;

    app.handle_input(app.keyconfig.context_menu).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));

    let finance_index = app
      .contexts
      .filtered_indices()
      .iter()
      .position(|&ri| app.contexts.rows[ri].name == "finance")
      .unwrap();
    app.contexts.table_state.select(Some(finance_index));

    app.handle_input(KeyCode::Char('\n')).await.unwrap();

    assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));
    assert_eq!(app.current_context_filter, "+finance -private");
  }

  async fn test_context_menu_enter_with_no_matches_does_not_select() {
    reset_test_context();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());

    app.handle_input(app.keyconfig.context_menu).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));

    for c in "zzz-no-match".chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }

    assert!(app.contexts.filtered_indices().is_empty());

    app.handle_input(KeyCode::Char('\n')).await.unwrap();

    assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));
    assert_eq!(app.current_context_filter, "");
  }

  async fn test_context_menu_selection_config_combinations_select_filtered_match_on_enter() {
    for (select_on_move, close_on_select) in [(false, false), (false, true), (true, false), (true, true)] {
      reset_test_context();

      let mut app = TaskwarriorTui::new("next", false).await.unwrap();
      assert!(app.update(true).await.is_ok());
      configure_context_menu_selection(&mut app, select_on_move, close_on_select);

      app.handle_input(app.keyconfig.context_menu).await.unwrap();
      assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));

      let initial_context_filter = app.current_context_filter.clone();
      for c in "work".chars() {
        app.handle_input(KeyCode::Char(c)).await.unwrap();
      }

      let expected_context_filter = selected_context_filter(&app).unwrap();
      let expected_during_search = if select_on_move {
        expected_context_filter.clone()
      } else {
        initial_context_filter.clone()
      };
      assert_eq!(
        app.current_context_filter, expected_during_search,
        "context combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );

      app.handle_input(KeyCode::Char('\n')).await.unwrap();

      let expected_mode = if close_on_select {
        Mode::Tasks(Action::Report)
      } else {
        Mode::Tasks(Action::ContextMenu)
      };
      assert_eq!(
        app.mode, expected_mode,
        "context combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );
      assert_eq!(
        app.current_context_filter, expected_context_filter,
        "context combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );
    }
  }

  async fn test_context_menu_selection_config_combinations_keep_menu_open_with_no_matches() {
    for (select_on_move, close_on_select) in [(false, false), (false, true), (true, false), (true, true)] {
      reset_test_context();

      let mut app = TaskwarriorTui::new("next", false).await.unwrap();
      assert!(app.update(true).await.is_ok());
      configure_context_menu_selection(&mut app, select_on_move, close_on_select);

      app.handle_input(app.keyconfig.context_menu).await.unwrap();
      assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));

      let initial_context_filter = app.current_context_filter.clone();
      for c in "zzz-no-match".chars() {
        app.handle_input(KeyCode::Char(c)).await.unwrap();
      }

      assert!(
        app.contexts.filtered_indices().is_empty(),
        "context combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );
      assert_eq!(
        app.current_context_filter, initial_context_filter,
        "context combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );

      app.handle_input(KeyCode::Char('\n')).await.unwrap();

      assert_eq!(
        app.mode,
        Mode::Tasks(Action::ContextMenu),
        "context combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );
      assert_eq!(
        app.current_context_filter, initial_context_filter,
        "context combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );
    }
  }

  async fn test_context_menu_selection_config_combinations_preserve_selection_while_filtering() {
    for (select_on_move, close_on_select) in [(false, false), (false, true), (true, false), (true, true)] {
      reset_test_context();

      let mut app = TaskwarriorTui::new("next", false).await.unwrap();
      assert!(app.update(true).await.is_ok());
      configure_context_menu_selection(&mut app, select_on_move, close_on_select);

      app.handle_input(app.keyconfig.context_menu).await.unwrap();
      assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));

      let work_index = app
        .contexts
        .filtered_indices()
        .iter()
        .position(|&ri| app.contexts.rows[ri].name == "work")
        .unwrap();
      app.contexts.table_state.select(Some(work_index));

      let initial_context_filter = app.current_context_filter.clone();
      let expected_selected_context_filter = selected_context_filter(&app).unwrap();

      app.handle_input(KeyCode::Char('o')).await.unwrap();

      assert_eq!(
        selected_context_filter(&app).as_deref(),
        Some(expected_selected_context_filter.as_str()),
        "context combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );

      let expected_active_context_filter = if select_on_move {
        expected_selected_context_filter.as_str()
      } else {
        initial_context_filter.as_str()
      };
      assert_eq!(
        app.current_context_filter.as_str(),
        expected_active_context_filter,
        "context combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );
    }
  }

  async fn test_context_menu_selection_config_combinations_move_to_top_when_selection_is_filtered_out() {
    for (select_on_move, close_on_select) in [(false, false), (false, true), (true, false), (true, true)] {
      reset_test_context();

      let mut app = TaskwarriorTui::new("next", false).await.unwrap();
      assert!(app.update(true).await.is_ok());
      configure_context_menu_selection(&mut app, select_on_move, close_on_select);

      app.handle_input(app.keyconfig.context_menu).await.unwrap();
      assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));

      let finance_index = app
        .contexts
        .filtered_indices()
        .iter()
        .position(|&ri| app.contexts.rows[ri].name == "finance")
        .unwrap();
      app.contexts.table_state.select(Some(finance_index));

      let initial_context_filter = app.current_context_filter.clone();
      for c in "work".chars() {
        app.handle_input(KeyCode::Char(c)).await.unwrap();
      }

      assert_eq!(
        selected_context_filter(&app).as_deref(),
        Some("-personal -private"),
        "context combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );

      let expected_active_context_filter = if select_on_move {
        "-personal -private"
      } else {
        initial_context_filter.as_str()
      };
      assert_eq!(
        app.current_context_filter.as_str(),
        expected_active_context_filter,
        "context combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );
    }
  }

  async fn test_context_menu_type_to_filter_selects_top_match_when_select_on_move_is_enabled() {
    reset_test_context();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    enable_context_menu_move_selection(&mut app);

    app.handle_input(app.keyconfig.context_menu).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));

    for c in "finance".chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }

    assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));
    assert_eq!(app.current_context_filter, selected_context_filter(&app).unwrap());
  }

  async fn test_context_menu_backspace_selects_top_match_and_stays_open_when_select_on_move_is_enabled() {
    reset_test_context();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    enable_context_menu_move_selection(&mut app);

    app.handle_input(app.keyconfig.context_menu).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));

    for c in "finance".chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }
    app.handle_input(KeyCode::Backspace).await.unwrap();

    assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));
    assert_eq!(app.current_context_filter, selected_context_filter(&app).unwrap());
  }

  async fn test_context_menu_escape_clears_search_selects_top_match_and_stays_open_when_select_on_move_is_enabled() {
    reset_test_context();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    enable_context_menu_move_selection(&mut app);

    app.handle_input(app.keyconfig.context_menu).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));

    for c in "finance".chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }
    app.handle_input(KeyCode::Esc).await.unwrap();

    assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));
    assert!(app.contexts.search.is_empty());
    assert_eq!(app.current_context_filter, selected_context_filter(&app).unwrap());
  }

  async fn test_context_menu_enter_with_no_matches_stays_open_when_select_on_move_is_enabled() {
    reset_test_context();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    enable_context_menu_move_selection(&mut app);

    app.handle_input(app.keyconfig.context_menu).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));

    let initial_context_filter = app.current_context_filter.clone();
    for c in "zzz-no-match".chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }

    assert!(app.contexts.filtered_indices().is_empty());
    assert_eq!(app.current_context_filter, initial_context_filter);

    app.handle_input(KeyCode::Char('\n')).await.unwrap();

    assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));
    assert_eq!(app.current_context_filter, initial_context_filter);
  }

  async fn test_context_menu_enter_selects_filtered_match_when_select_on_move_is_enabled() {
    reset_test_context();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    enable_context_menu_move_selection(&mut app);

    app.handle_input(app.keyconfig.context_menu).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::ContextMenu));

    for c in "finance".chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }

    let expected_context_filter = selected_context_filter(&app).unwrap();

    app.handle_input(KeyCode::Char('\n')).await.unwrap();

    assert_eq!(app.mode, Mode::Tasks(Action::Report));
    assert_eq!(app.current_context_filter, expected_context_filter);
  }
  async fn test_report_menu_enter_closes_menu() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());

    app.handle_input(app.keyconfig.report_menu).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));

    let day_index = app.reports.rows.iter().position(|row| row.name == "day").unwrap();
    app.reports.table_state.select(Some(day_index));

    app.handle_input(KeyCode::Char('\n')).await.unwrap();

    assert_eq!(app.mode, Mode::Tasks(Action::Report));
    assert_eq!(app.report, "day");
    assert_eq!(app.config.filter.trim(), "status:pending");
  }

  async fn test_report_menu_digits_select_numbered_filtered_rows() {
    for close_on_select in [false, true] {
      let mut app = TaskwarriorTui::new("next", false).await.unwrap();
      app.update(true).await.unwrap();
      app.config.uda_report_menu_close_on_select = close_on_select;
      app.handle_input(KeyCode::Char('r')).await.unwrap();
      app.reports.update_data(
        "next",
        "report.all.columns id\nreport.all.filter status:any\nreport.day.columns id\nreport.day.filter status:pending\nreport.next.columns id\nreport.next.filter status:pending\nuda.taskwarrior-tui.report.next.order 1\n",
      );
      app.reports.search = "pending".into();
      app.restore_report_selection(None);

      let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
      terminal.draw(|frame| app.draw_report_menu(frame, 100, 100)).unwrap();
      let rendered = buffer_view(terminal.backend().buffer());
      assert!(rendered.contains("1. next"));
      assert!(rendered.contains("2. day"));
      assert!(!rendered.contains("all"));

      app.handle_input(KeyCode::Char('9')).await.unwrap();
      assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));
      assert_eq!(app.report, "next");
      assert_eq!(app.reports.search, "pending");

      app.handle_input(KeyCode::Char('2')).await.unwrap();
      assert_eq!(app.mode, Mode::Tasks(Action::Report));
      assert_eq!(app.report, "day");
      assert_eq!(app.config.filter.trim(), "status:pending");
      assert_eq!(app.reports.search, "pending");
      app.wait_for_writes();

      app.handle_input(KeyCode::Char('r')).await.unwrap();
      let first_report = app.reports.rows[0].name.clone();
      app.handle_input(KeyCode::Char('1')).await.unwrap();
      assert_eq!(app.report, first_report);
      assert_eq!(app.mode, Mode::Tasks(Action::Report));
      app.wait_for_writes();
    }
  }

  async fn test_report_menu_refresh_error_keeps_reports() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.update(true).await.unwrap();
    let before = app.reports.rows.iter().map(|row| row.name.clone()).collect::<Vec<_>>();
    app.task_exe = "missing-task-executable-for-picker-test".into();
    app.handle_input(KeyCode::Char('r')).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::Error));
    assert!(app.error.is_some());
    assert_eq!(app.reports.rows.iter().map(|row| row.name.clone()).collect::<Vec<_>>(), before);
  }

  async fn test_report_menu_refreshes_and_exports_waiting_tasks() {
    reset_test_context();
    for args in [
      vec!["add", "picker waiting regression", "wait:tomorrow"],
      vec!["add", "picker pending regression"],
    ] {
      let output = std::process::Command::new(task_exe()).arg("rc.hooks=off").args(args).output().unwrap();
      assert!(output.status.success());
    }
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.update(true).await.unwrap();
    app.reports.rows.retain(|row| row.name != "waiting");
    app.handle_input(KeyCode::Char('r')).await.unwrap();
    assert!(app.reports.rows.iter().any(|row| row.name == "waiting"));

    let output = std::process::Command::new(task_exe())
      .args(["rc.color=off", "rc.verbose=nothing", "reports"])
      .output()
      .unwrap();
    assert!(output.status.success());
    for name in String::from_utf8_lossy(&output.stdout)
      .lines()
      .filter_map(|line| line.split_whitespace().next())
    {
      if name == "Report" || name.starts_with('-') || name.parse::<usize>().is_ok() {
        continue;
      }
      // `task reports` also lists native charts and aggregate commands. They
      // have no task-table columns and are not exportable report names.
      if [
        "burndown.daily",
        "burndown.monthly",
        "burndown.weekly",
        "ghistory.annual",
        "ghistory.monthly",
        "history.annual",
        "history.monthly",
        "information",
        "projects",
        "summary",
        "tags",
      ]
      .contains(&name)
      {
        continue;
      }
      assert!(app.reports.rows.iter().any(|row| row.name == name), "Missing native report {name}");
    }
    for c in "waiting".chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }
    let first = app.reports.filtered_indices()[0];
    assert_eq!(app.reports.rows[first].name, "waiting");
    assert_eq!(app.report_selected_row_index(), Some(first));
    app.handle_input(KeyCode::Char('1')).await.unwrap();
    assert_eq!(app.report, "waiting");
    assert_eq!(app.config.filter.trim(), "+WAITING");

    let native = std::process::Command::new(task_exe())
      .args([
        "rc.color=off",
        "rc.verbose=nothing",
        "rc.report.waiting.columns=uuid",
        "rc.report.waiting.labels=UUID",
        "waiting",
      ])
      .output()
      .unwrap();
    assert!(native.status.success());
    let expected = String::from_utf8_lossy(&native.stdout)
      .lines()
      .filter_map(|line| Uuid::parse_str(line.trim()).ok())
      .map(|uuid| uuid.to_string())
      .collect::<HashSet<_>>();
    let actual = app.tasks.iter().map(|task| task.uuid().to_string()).collect::<HashSet<_>>();
    assert!(!expected.is_empty());
    assert_eq!(actual, expected);
    assert!(app.tasks.iter().any(|task| task.description() == "picker waiting regression"));
    assert!(!app.tasks.iter().any(|task| task.description() == "picker pending regression"));
  }

  async fn test_report_menu_enter_can_stay_open() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    app.config.uda_report_menu_close_on_select = false;

    app.handle_input(app.keyconfig.report_menu).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));

    let day_index = app.reports.rows.iter().position(|row| row.name == "day").unwrap();
    app.reports.table_state.select(Some(day_index));

    app.handle_input(KeyCode::Char('\n')).await.unwrap();

    assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));
    assert_eq!(app.report, "day");
    assert_eq!(app.config.filter.trim(), "status:pending");
  }

  async fn test_report_menu_enter_with_no_matches_does_not_select() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());

    app.handle_input(app.keyconfig.report_menu).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));

    for c in "zzz-no-match".chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }

    assert!(app.reports.filtered_indices().is_empty());

    app.handle_input(KeyCode::Char('\n')).await.unwrap();

    assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));
    assert_eq!(app.report, "next");
    assert_eq!(app.config.filter.trim(), "(status:pending or status:waiting)");
  }

  async fn test_report_menu_selection_config_combinations_select_filtered_match_on_enter() {
    for (select_on_move, close_on_select) in [(false, false), (false, true), (true, false), (true, true)] {
      let mut app = TaskwarriorTui::new("next", false).await.unwrap();
      assert!(app.update(true).await.is_ok());
      configure_report_menu_selection(&mut app, select_on_move, close_on_select);

      app.handle_input(app.keyconfig.report_menu).await.unwrap();
      assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));

      let initial_report = app.report.clone();
      for c in "day".chars() {
        app.handle_input(KeyCode::Char(c)).await.unwrap();
      }

      let expected_report = selected_report_name(&app).unwrap();
      let expected_during_search = if select_on_move {
        expected_report.clone()
      } else {
        initial_report.clone()
      };
      assert_eq!(
        app.report, expected_during_search,
        "report combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );

      app.handle_input(KeyCode::Char('\n')).await.unwrap();

      let expected_mode = if close_on_select {
        Mode::Tasks(Action::Report)
      } else {
        Mode::Tasks(Action::ReportMenu)
      };
      assert_eq!(
        app.mode, expected_mode,
        "report combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );
      assert_eq!(
        app.report, expected_report,
        "report combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );
    }
  }

  async fn test_report_menu_selection_config_combinations_keep_menu_open_with_no_matches() {
    for (select_on_move, close_on_select) in [(false, false), (false, true), (true, false), (true, true)] {
      let mut app = TaskwarriorTui::new("next", false).await.unwrap();
      assert!(app.update(true).await.is_ok());
      configure_report_menu_selection(&mut app, select_on_move, close_on_select);

      app.handle_input(app.keyconfig.report_menu).await.unwrap();
      assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));

      let initial_report = app.report.clone();
      for c in "zzz-no-match".chars() {
        app.handle_input(KeyCode::Char(c)).await.unwrap();
      }

      assert!(
        app.reports.filtered_indices().is_empty(),
        "report combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );
      assert_eq!(
        app.report, initial_report,
        "report combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );

      app.handle_input(KeyCode::Char('\n')).await.unwrap();

      assert_eq!(
        app.mode,
        Mode::Tasks(Action::ReportMenu),
        "report combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );
      assert_eq!(
        app.report, initial_report,
        "report combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );
    }
  }

  async fn test_report_menu_selection_config_combinations_preserve_selection_while_filtering() {
    for (select_on_move, close_on_select) in [(false, false), (false, true), (true, false), (true, true)] {
      let mut app = TaskwarriorTui::new("next", false).await.unwrap();
      assert!(app.update(true).await.is_ok());
      configure_report_menu_selection(&mut app, select_on_move, close_on_select);

      app.handle_input(app.keyconfig.report_menu).await.unwrap();
      assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));

      let recurring_index = app.reports.rows.iter().position(|row| row.name == "recurring").unwrap();
      app.reports.table_state.select(Some(recurring_index));

      let initial_report = app.report.clone();
      let expected_selected_report = selected_report_name(&app).unwrap();

      app.handle_input(KeyCode::Char('r')).await.unwrap();

      assert_eq!(
        selected_report_name(&app).as_deref(),
        Some(expected_selected_report.as_str()),
        "report combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );

      let expected_active_report = if select_on_move {
        expected_selected_report.as_str()
      } else {
        initial_report.as_str()
      };
      assert_eq!(
        app.report.as_str(),
        expected_active_report,
        "report combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );
    }
  }

  async fn test_report_menu_selection_config_combinations_move_to_top_when_selection_is_filtered_out() {
    for (select_on_move, close_on_select) in [(false, false), (false, true), (true, false), (true, true)] {
      let mut app = TaskwarriorTui::new("next", false).await.unwrap();
      assert!(app.update(true).await.is_ok());
      configure_report_menu_selection(&mut app, select_on_move, close_on_select);

      app.handle_input(app.keyconfig.report_menu).await.unwrap();
      assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));

      let day_index = app.reports.rows.iter().position(|row| row.name == "day").unwrap();
      app.reports.table_state.select(Some(day_index));

      let initial_report = app.report.clone();
      for c in "re".chars() {
        app.handle_input(KeyCode::Char(c)).await.unwrap();
      }

      assert_eq!(
        selected_report_name(&app).as_deref(),
        Some("ready"),
        "report combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );

      let expected_active_report = if select_on_move { "ready" } else { initial_report.as_str() };
      assert_eq!(
        app.report.as_str(),
        expected_active_report,
        "report combo select_on_move={select_on_move} close_on_select={close_on_select}"
      );
    }
  }

  async fn test_report_menu_type_to_filter_selects_top_match_when_select_on_move_is_enabled() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    enable_report_menu_move_selection(&mut app);

    app.handle_input(app.keyconfig.report_menu).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));

    for c in "day".chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }

    assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));
    assert_eq!(app.report, selected_report_name(&app).unwrap());
  }

  async fn test_report_menu_backspace_selects_top_match_and_stays_open_when_select_on_move_is_enabled() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    enable_report_menu_move_selection(&mut app);

    app.handle_input(app.keyconfig.report_menu).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));

    for c in "recurring".chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }
    for _ in 0..7 {
      app.handle_input(KeyCode::Backspace).await.unwrap();
    }

    assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));
    assert_eq!(app.reports.search, "re");
    assert_eq!(app.report, selected_report_name(&app).unwrap());
  }

  async fn test_report_menu_escape_clears_search_selects_top_match_and_stays_open_when_select_on_move_is_enabled() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    enable_report_menu_move_selection(&mut app);

    app.handle_input(app.keyconfig.report_menu).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));

    for c in "day".chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }
    app.handle_input(KeyCode::Esc).await.unwrap();

    assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));
    assert!(app.reports.search.is_empty());
    assert_eq!(app.report, selected_report_name(&app).unwrap());
  }

  async fn test_report_menu_enter_with_no_matches_stays_open_when_select_on_move_is_enabled() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    enable_report_menu_move_selection(&mut app);

    app.handle_input(app.keyconfig.report_menu).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));

    let initial_report = app.report.clone();
    for c in "zzz-no-match".chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }

    assert!(app.reports.filtered_indices().is_empty());
    assert_eq!(app.report, initial_report);

    app.handle_input(KeyCode::Char('\n')).await.unwrap();

    assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));
    assert_eq!(app.report, initial_report);
  }

  async fn test_report_menu_enter_selects_filtered_match_when_select_on_move_is_enabled() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    enable_report_menu_move_selection(&mut app);

    app.handle_input(app.keyconfig.report_menu).await.unwrap();
    assert_eq!(app.mode, Mode::Tasks(Action::ReportMenu));

    for c in "day".chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }

    let expected_report = selected_report_name(&app).unwrap();

    app.handle_input(KeyCode::Char('\n')).await.unwrap();

    assert_eq!(app.mode, Mode::Tasks(Action::Report));
    assert_eq!(app.report, expected_report);
  }

  async fn test_task_context() {
    reset_test_context();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();

    assert!(app.update(true).await.is_ok());

    app.context_select().unwrap();

    assert_eq!(app.tasks.len(), 26);
    assert_eq!(app.current_context_filter, "");

    assert_eq!(app.contexts.table_state.current_selection(), Some(0));
    app.context_next();
    app.context_next();
    app.context_select().unwrap();
    assert_eq!(app.contexts.table_state.current_selection(), Some(2));

    assert!(app.update(true).await.is_ok());

    assert_eq!(app.tasks.len(), 1);
    assert_eq!(app.current_context_filter, "+finance -private");

    assert_eq!(app.contexts.table_state.current_selection(), Some(2));
    app.context_previous();
    app.context_previous();
    app.context_select().unwrap();
    assert_eq!(app.contexts.table_state.current_selection(), Some(0));

    assert!(app.update(true).await.is_ok());

    assert_eq!(app.tasks.len(), 26);
    assert_eq!(app.current_context_filter, "");
  }

  async fn test_task_tomorrow() {
    let total_tasks: u64 = 26;

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    assert_eq!(app.tasks.len(), total_tasks as usize);
    assert_eq!(app.current_context_filter, "");

    let now = Local::now();
    let now = TimeZone::from_utc_datetime(now.offset(), &now.naive_utc());

    let mut command = std::process::Command::new(&task_exe());
    command.arg("add");
    let tomorrow = now + chrono::Duration::days(1);
    let message = format!(
      "'new task for testing tomorrow' due:{:04}-{:02}-{:02}",
      tomorrow.year(),
      tomorrow.month(),
      tomorrow.day(),
    );

    let shell = message.as_str().replace("'", "\\'");
    let cmd = shlex::split(&shell).unwrap();
    for s in cmd {
      command.arg(&s);
    }
    let output = command.output().unwrap();
    let s = String::from_utf8_lossy(&output.stdout);
    let re = Regex::new(r"^Created task (?P<task_id>\d+).\n$").unwrap();
    let caps = re.captures(&s).unwrap();

    let task_id = caps["task_id"].parse::<u64>().unwrap();
    assert_eq!(task_id, total_tasks + 1);

    assert!(app.update(true).await.is_ok());
    assert_eq!(app.tasks.len(), (total_tasks + 1) as usize);
    assert_eq!(app.current_context_filter, "");

    let task = app.task_by_id(task_id).unwrap();
    assert_task_has_tags(&task, &["DUE", "MONTH", "PENDING", "QUARTER", "TOMORROW", "UDA", "UNBLOCKED", "YEAR"]);

    let output = std::process::Command::new(&task_exe())
      .arg("rc.confirmation=off")
      .arg("undo")
      .output()
      .unwrap();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    assert_eq!(app.tasks.len(), total_tasks as usize);
    assert_eq!(app.current_context_filter, "");
  }

  async fn test_task_earlier_today() {
    let total_tasks: u64 = 26;

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    assert_eq!(app.tasks.len(), total_tasks as usize);
    assert_eq!(app.current_context_filter, "");

    let now = Local::now();
    let now = TimeZone::from_utc_datetime(now.offset(), &now.naive_utc());

    let mut command = std::process::Command::new(&task_exe());
    command.arg("add");
    let message = "'new task for testing earlier today' due:now";

    let shell = message.replace("'", "\\'");
    let cmd = shlex::split(&shell).unwrap();
    for s in cmd {
      command.arg(&s);
    }
    let output = command.output().unwrap();
    let s = String::from_utf8_lossy(&output.stdout);
    let re = Regex::new(r"^Created task (?P<task_id>\d+).\n$").unwrap();
    let caps = re.captures(&s).unwrap();
    let task_id = caps["task_id"].parse::<u64>().unwrap();
    assert_eq!(task_id, total_tasks + 1);

    assert!(app.update(true).await.is_ok());
    assert_eq!(app.tasks.len(), (total_tasks + 1) as usize);
    assert_eq!(app.current_context_filter, "");

    let task = app.task_by_id(task_id).unwrap();
    assert_task_has_tags(
      &task,
      &[
        "DUE",
        "DUETODAY",
        "MONTH",
        "OVERDUE",
        "PENDING",
        "QUARTER",
        "TODAY",
        "UDA",
        "UNBLOCKED",
        "YEAR",
      ],
    );

    let output = std::process::Command::new(&task_exe())
      .arg("rc.confirmation=off")
      .arg("undo")
      .output()
      .unwrap();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    assert_eq!(app.tasks.len(), total_tasks as usize);
    assert_eq!(app.current_context_filter, "");
  }

  async fn test_task_later_today() {
    let total_tasks: u64 = 26;

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    assert_eq!(app.tasks.len(), total_tasks as usize);
    assert_eq!(app.current_context_filter, "");

    let now = Local::now();
    let now = TimeZone::from_utc_datetime(now.offset(), &now.naive_utc());

    let mut command = std::process::Command::new(&task_exe());
    command.arg("add");
    let later_today = now
      .with_hour(23)
      .and_then(|dt| dt.with_minute(59))
      .and_then(|dt| dt.with_second(59))
      .unwrap();
    assert!(later_today > now, "cannot exercise the later-today path at the end of the local day");
    let message = format!(
      "'new task for testing later today' due:'{:04}-{:02}-{:02}T{:02}:{:02}:{:02}'",
      later_today.year(),
      later_today.month(),
      later_today.day(),
      later_today.hour(),
      later_today.minute(),
      later_today.second(),
    );

    let shell = message.as_str().replace("'", "\\'");
    let cmd = shlex::split(&shell).unwrap();
    for s in cmd {
      command.arg(&s);
    }
    let output = command.output().unwrap();
    let s = String::from_utf8_lossy(&output.stdout);
    let re = Regex::new(r"^Created task (?P<task_id>\d+).\n$").unwrap();
    let caps = re.captures(&s).unwrap();
    let task_id = caps["task_id"].parse::<u64>().unwrap();
    assert_eq!(task_id, total_tasks + 1);

    assert!(app.update(true).await.is_ok());
    assert_eq!(app.tasks.len(), (total_tasks + 1) as usize);
    assert_eq!(app.current_context_filter, "");

    let task = app.task_by_id(task_id).unwrap();
    assert_task_has_tags(
      &task,
      &["DUE", "DUETODAY", "MONTH", "PENDING", "QUARTER", "TODAY", "UDA", "UNBLOCKED", "YEAR"],
    );

    let output = std::process::Command::new(&task_exe())
      .arg("rc.confirmation=off")
      .arg("undo")
      .output()
      .unwrap();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    assert!(app.update(true).await.is_ok());
    assert_eq!(app.tasks.len(), total_tasks as usize);
    assert_eq!(app.current_context_filter, "");
  }

  async fn test_draw_empty_task_report() {
    let mut expected = Buffer::with_lines(vec![
      " Tasks   Projects   Timesheet   Calendanext [none]",
      "                                                  ",
      "                                                  ",
      "                                                  ",
      "                                                  ",
      "                                                  ",
      "                                                  ",
      "──────────────────────────────────────────────────",
      "Task not found                                    ",
      "                                                  ",
      "                                                  ",
      "                                                  ",
      "                                                  ",
      "r report: next  s act  b brief  S sync  x done    ",
      "(status:pending or status:waiting)                ",
    ]);

    for i in 0..=49 {
      // First line
      expected[(i, 0)].set_style(Style::default().add_modifier(Modifier::REVERSED));
    }
    for i in 1..=5 {
      // Tasks
      expected[(i, 0)].set_style(Style::default().add_modifier(Modifier::BOLD).add_modifier(Modifier::REVERSED));
    }
    for i in 0..=49 {
      // Command line
      expected[(i, 13)].set_style(Style::default().add_modifier(Modifier::REVERSED));
    }

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.task_info_location_override = Some(TaskInfoLocation::Bottom);

    app.task_report_next();
    app.context_next();

    let total_tasks: u64 = 0;

    assert!(app.update(true).await.is_ok());
    assert_eq!(app.tasks.len(), total_tasks as usize);
    assert_eq!(app.current_context_filter, "");

    let now = Local::now();
    let now = TimeZone::from_utc_datetime(now.offset(), &now.naive_utc());

    app.update(true).await.unwrap();

    let backend = TestBackend::new(50, 15);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
      .draw(|f| {
        app.draw(f);
      })
      .unwrap();

    assert_eq!(terminal.backend().size().unwrap(), expected.area.into());
    terminal.backend().assert_buffer(&expected);
  }

  async fn test_draw_task_report_with_extended_modify_command() {
    let mut expected1 = Buffer::with_lines(vec![
      "Modify Task 10           ",
      " based on your .taskrc   ",
      "                         ",
    ]);

    let mut expected2 = Buffer::with_lines(vec![
      "Modify Task 10           ",
      "Support color for tasks b",
      "                         ",
    ]);

    for i in 0..=13 {
      // Task
      expected1[(i, 0)].set_style(Style::default().add_modifier(Modifier::BOLD));
      expected2[(i, 0)].set_style(Style::default().add_modifier(Modifier::BOLD));
    }
    for i in 0..=24 {
      // Command line
      expected1[(i, 0)].set_style(Style::default().add_modifier(Modifier::REVERSED));
      expected2[(i, 0)].set_style(Style::default().add_modifier(Modifier::REVERSED));
    }

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();

    let total_tasks: u64 = 26;

    assert!(app.update(true).await.is_ok());
    assert_eq!(app.tasks.len(), total_tasks as usize);
    assert_eq!(app.current_context_filter, "");

    let now = Local::now();
    let now = TimeZone::from_utc_datetime(now.offset(), &now.naive_utc());

    app.mode = Mode::Tasks(Action::Modify);
    match app.task_table_state.mode() {
      TableMode::SingleSelection => match app.task_current() {
        Some(t) => {
          let s = format!("{} ", t.description());
          app.modify.update(&s, s.as_str().len(), &mut app.changes)
        }
        None => app.modify.update("", 0, &mut app.changes),
      },
      TableMode::MultipleSelection => app.modify.update("", 0, &mut app.changes),
    }

    app.update(true).await.unwrap();

    let backend = TestBackend::new(25, 3);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
      .draw(|f| {
        let rects = Layout::default()
          .direction(Direction::Vertical)
          .constraints([Constraint::Min(0), Constraint::Length(3)].as_ref())
          .split(f.area());

        let taskwarrior_position = TaskwarriorTui::get_position(&app.modify);
        let position = Position::new(
          std::cmp::min(rects[1].x + taskwarrior_position as u16, rects[1].x + rects[1].width.saturating_sub(2)),
          rects[1].y + 1,
        );
        f.set_cursor_position(position);
        f.render_widget(Clear, rects[1]);
        let selected = app.current_selection;
        let task_ids = if app.tasks.is_empty() {
          vec!["0".to_string()]
        } else {
          match app.task_table_state.mode() {
            TableMode::SingleSelection => {
              vec![app.tasks[selected].id().unwrap_or_default().to_string()]
            }
            TableMode::MultipleSelection => {
              let mut tids = vec![];
              for uuid in app.marked.iter() {
                if let Some(t) = app.task_by_uuid(*uuid) {
                  tids.push(t.id().unwrap_or_default().to_string());
                }
              }
              tids
            }
          }
        };
        let label = if task_ids.len() > 1 {
          format!("Modify Tasks {}", task_ids.join(","))
        } else {
          format!("Modify Task {}", task_ids.join(","))
        };
        app.draw_command(
          f,
          rects[1],
          app.modify.as_str(),
          (Span::styled(label, Style::default().add_modifier(Modifier::BOLD)), None),
          taskwarrior_position,
          true,
          app.error.clone(),
          None,
        );
      })
      .unwrap();

    assert_eq!(terminal.backend().size().unwrap(), expected1.area.into());
    terminal.backend().assert_buffer(&expected1);

    app.modify.move_home();

    terminal
      .draw(|f| {
        let rects = Layout::default()
          .direction(Direction::Vertical)
          .constraints([Constraint::Min(0), Constraint::Length(3)].as_ref())
          .split(f.area());

        let taskwarrior_position = TaskwarriorTui::get_position(&app.modify);
        let position = Position::new(
          std::cmp::min(rects[1].x + taskwarrior_position as u16, rects[1].x + rects[1].width.saturating_sub(2)),
          rects[1].y + 1,
        );
        f.set_cursor_position(position);
        f.render_widget(Clear, rects[1]);
        let selected = app.current_selection;
        let task_ids = if app.tasks.is_empty() {
          vec!["0".to_string()]
        } else {
          match app.task_table_state.mode() {
            TableMode::SingleSelection => {
              vec![app.tasks[selected].id().unwrap_or_default().to_string()]
            }
            TableMode::MultipleSelection => {
              let mut tids = vec![];
              for uuid in app.marked.iter() {
                if let Some(t) = app.task_by_uuid(*uuid) {
                  tids.push(t.id().unwrap_or_default().to_string());
                }
              }
              tids
            }
          }
        };
        let label = if task_ids.len() > 1 {
          format!("Modify Tasks {}", task_ids.join(","))
        } else {
          format!("Modify Task {}", task_ids.join(","))
        };
        app.draw_command(
          f,
          rects[1],
          app.modify.as_str(),
          (Span::styled(label, Style::default().add_modifier(Modifier::BOLD)), None),
          taskwarrior_position,
          true,
          app.error.clone(),
          None,
        );
      })
      .unwrap();

    assert_eq!(terminal.backend().size().unwrap(), expected2.area.into());
    terminal.backend().assert_buffer(&expected2);
  }

  async fn test_draw_task_report() {
    let mut expected = Buffer::with_lines(vec![
      "╭Task|Calendar───────────────────────────────────╮",
      "│  ID Age Deps P Projec Tag     Due Descrip Urg  │",
      "│                                                │",
      "│• 27 0s       U                    new ta… 15.00│",
      "│  28 0s       U        none        new ta… 15.00│",
      "╰────────────────────────────────────────────────╯",
      "╭Task 27─────────────────────────────────────────╮",
      "│                                                │",
      "│Name          Value                             │",
      "│------------- ----------------------------------│",
      "│ID            27                                │",
      "╰────────────────────────────────────────────────╯",
      "╭Filter Tasks────────────────────────────────────╮",
      "│(status:pending or status:waiting)              │",
      "╰────────────────────────────────────────────────╯",
    ]);

    for i in 1..=4 {
      // Task
      expected[(i, 0)].set_style(Style::default().add_modifier(Modifier::BOLD));
    }
    for i in 6..=13 {
      // Calendar
      expected[(i, 0)].set_style(Style::default().add_modifier(Modifier::DIM));
    }

    for r in &[
      1..=4,   // ID
      6..=8,   // Age
      10..=13, // Deps
      15..=15, // P
      17..=22, // Projec
      24..=30, // Tag
      32..=34, // Due
      36..=42, // Descr
      44..=48, // Urg
    ] {
      for i in r.clone() {
        expected[(i, 1)].set_style(Style::default().add_modifier(Modifier::UNDERLINED));
      }
    }

    for i in 1..expected.area().width - 1 {
      expected[(i, 3)].set_style(Style::default().fg(Color::Indexed(1)).bg(Color::Reset).add_modifier(Modifier::BOLD));
    }

    for i in 1..expected.area().width - 1 {
      expected[(i, 4)].set_style(Style::default().fg(Color::Indexed(1)).bg(Color::Indexed(4)));
    }

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.task_info_location_override = Some(TaskInfoLocation::Bottom);

    app.task_report_next();
    app.context_next();

    let total_tasks: u64 = 26;

    assert!(app.update(true).await.is_ok());
    assert_eq!(app.tasks.len(), total_tasks as usize);
    assert_eq!(app.current_context_filter, "");

    let now = Local::now();
    let now = TimeZone::from_utc_datetime(now.offset(), &now.naive_utc());

    let mut command = std::process::Command::new(&task_exe());
    command.arg("add");
    let message = "'new task 1 for testing draw' priority:U";

    let shell = message.replace("'", "\\'");
    let cmd = shlex::split(&shell).unwrap();
    for s in cmd {
      command.arg(&s);
    }
    let output = command.output().unwrap();
    let s = String::from_utf8_lossy(&output.stdout);
    let re = Regex::new(r"^Created task (?P<task_id>\d+).\n$").unwrap();
    let caps = re.captures(&s).unwrap();
    let task_id = caps["task_id"].parse::<u64>().unwrap();
    assert_eq!(task_id, total_tasks + 1);

    let mut command = std::process::Command::new(&task_exe());
    command.arg("add");
    let message = "'new task 2 for testing draw' priority:U +none";

    let shell = message.replace("'", "\\'");
    let cmd = shlex::split(&shell).unwrap();
    for s in cmd {
      command.arg(&s);
    }
    let output = command.output().unwrap();
    let s = String::from_utf8_lossy(&output.stdout);
    let re = Regex::new(r"^Created task (?P<task_id>\d+).\n$").unwrap();
    let caps = re.captures(&s).unwrap();
    let task_id = caps["task_id"].parse::<u64>().unwrap();
    assert_eq!(task_id, total_tasks + 2);

    app.task_report_next();
    app.task_report_previous();
    app.task_report_next_page();
    app.task_report_previous_page();
    app.task_report_bottom();
    app.task_report_top();
    app.update(true).await.unwrap();

    let backend = TestBackend::new(50, 15);
    let mut terminal = Terminal::new(backend).unwrap();
    app.task_report_info_show = !app.task_report_info_show;
    terminal
      .draw(|f| {
        app.draw(f);
        app.draw(f);
      })
      .unwrap();
    app.task_report_info_show = !app.task_report_info_show;
    terminal
      .draw(|f| {
        app.draw(f);
        app.draw(f);
      })
      .unwrap();

    let output = std::process::Command::new(&task_exe())
      .arg("rc.confirmation=off")
      .arg("undo")
      .output()
      .unwrap();
    let output = std::process::Command::new(&task_exe())
      .arg("rc.confirmation=off")
      .arg("undo")
      .output()
      .unwrap();

    assert_eq!(terminal.backend().size().unwrap(), expected.area.into());
    terminal.backend().assert_buffer(&expected);
  }

  async fn test_draw_calendar() {
    let mut expected = Buffer::with_lines(vec![
      " Tasks   Projects   Timesheet   Calendanext [none]",
      "                                                  ",
      "                       2020                       ",
      "                                                  ",
      "         January               February           ",
      "   Su Mo Tu We Th Fr Sa  Su Mo Tu We Th Fr Sa     ",
      "             1  2  3  4                     1     ",
      "    5  6  7  8  9 10 11   2  3  4  5  6  7  8     ",
      "   12 13 14 15 16 17 18   9 10 11 12 13 14 15     ",
      "   19 20 21 22 23 24 25  16 17 18 19 20 21 22     ",
      "   26 27 28 29 30 31     23 24 25 26 27 28 29     ",
      "                                                  ",
      "                                                  ",
      "                                                  ",
      "                                                  ",
    ]);

    for i in 0..=49 {
      // First line
      expected[(i, 0)].set_style(Style::default().add_modifier(Modifier::REVERSED));
    }
    for i in 32..=38 {
      // Calendar
      expected[(i, 0)].set_style(Style::default().add_modifier(Modifier::BOLD).add_modifier(Modifier::REVERSED));
    }

    for i in 0..=49 {
      expected[(i, 2)].set_style(Style::default().add_modifier(Modifier::UNDERLINED));
    }

    for i in 3..=22 {
      expected[(i, 4)].set_style(Style::default().bg(Color::Reset));
    }

    for i in 25..=44 {
      expected[(i, 4)].set_style(Style::default().bg(Color::Reset));
    }

    for i in 3..=22 {
      expected[(i, 5)].set_style(Style::default().bg(Color::Reset).add_modifier(Modifier::UNDERLINED));
    }

    for i in 25..=44 {
      expected[(i, 5)].set_style(Style::default().bg(Color::Reset).add_modifier(Modifier::UNDERLINED));
    }

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();

    app.task_report_next();
    app.context_next();
    app.update(true).await.unwrap();

    app.calendar_year = 2020;
    app.mode = Mode::Calendar;
    let footer = app.shortcut_legend(50);
    for x in 0..50 {
      expected[(x, 14)].set_style(app.config.uda_style_command);
    }
    for (x, c) in footer.chars().enumerate() {
      expected[(x as u16, 14)]
        .set_symbol(&c.to_string())
        .set_style(app.config.uda_style_command);
    }

    app.update(true).await.unwrap();

    let backend = TestBackend::new(50, 15);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
      .draw(|f| {
        app.draw(f);
        app.draw(f);
      })
      .unwrap();

    assert_eq!(terminal.backend().size().unwrap(), expected.area.into());
    terminal.backend().assert_buffer(&expected);
  }

  async fn test_draw_help_popup() {
    let mut expected = Buffer::with_lines(vec![
      "╭Help──────────────────────────────────╮",
      "│# Keybindings                         │",
      "│                                      │",
      "│Keybindings:                          │",
      "│                                      │",
      "│    Esc:                              │",
      "│                                      │",
      "│    ]: Next view                      │",
      "│                                      │",
      "│    [: Previous view                  │",
      "╰──────────────────────────────────────╯",
      "  6% ───────────────────────────────────",
    ]);

    for i in 1..=4 {
      // Calendar
      expected[(i, 0)].set_style(Style::default().add_modifier(Modifier::BOLD));
    }
    expected[(3, 11)].set_style(Style::default().fg(Color::Reset));
    expected[(4, 11)].set_style(Style::default().fg(Color::Reset));
    expected[(5, 11)].set_style(Style::default().fg(Color::Gray));
    expected[(6, 11)].set_style(Style::default().fg(Color::Gray));

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();

    app.mode = Mode::Tasks(Action::HelpPopup);
    app.task_report_next();
    app.context_next();
    app.update(true).await.unwrap();

    let backend = TestBackend::new(40, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
      .draw(|f| {
        app.draw_help_popup(f, 100, 100);
      })
      .unwrap();

    assert_eq!(terminal.backend().size().unwrap(), expected.area.into());
    terminal.backend().assert_buffer(&expected);
  }

  async fn test_draw_timesheet_styles_week_headers_with_actions() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();

    let header_style = Style::default().add_modifier(Modifier::BOLD);
    let active_style = Style::default().fg(Color::Indexed(2));
    let completed_style = Style::default().fg(Color::Indexed(1));
    let alternate_style = Style::default().bg(Color::Indexed(4));
    let footnote_style = Style::default().fg(Color::Indexed(3));

    app.config.color.insert("color.label".to_string(), header_style);
    app.config.color.insert("color.active".to_string(), active_style);
    app.config.color.insert("color.completed".to_string(), completed_style);
    app.config.color.insert("color.alternate".to_string(), alternate_style);
    app.config.color.insert("color.footnote".to_string(), footnote_style);

    app.timesheet_data = [
      "Wk  Date       Day ID       Action    Project Due Task",
      "--- ---------- --- -------- --------- ------- --- ----------------",
      "W14 2026-04-05 Sun 1        Started               first-week-started",
      "                   first-week continuation",
      "",
      "W15 2026-04-12 Sun 2        Started               second-week-started",
      "                   fa6b0fe3 Completed             second-week-completed",
      "2 completed, 2 started.",
    ]
    .join("\n");
    app.timesheet_line_count = app.timesheet_data.lines().count() as u16;

    let lines = app.styled_timesheet_lines();
    assert_eq!(lines[2].style.fg, active_style.fg);
    assert_eq!(lines[3].style.fg, active_style.fg);
    assert_eq!(lines[5].style.fg, active_style.fg);
    assert_eq!(lines[5].style.bg, alternate_style.bg);
    assert_eq!(lines[6].style.fg, completed_style.fg);
    assert_eq!(lines[6].style.bg, alternate_style.bg);
    assert_eq!(lines[7].style.fg, footnote_style.fg);
  }

  async fn test_update_timesheet_uses_current_week_events() {
    let started_description = "timesheet-started";
    let completed_description = "timesheet-completed";
    let now = Local::now();
    let started_entry = now - chrono::Duration::minutes(4);
    let started_start = now - chrono::Duration::minutes(3);
    let completed_entry = now - chrono::Duration::minutes(2);
    let completed_end = now - chrono::Duration::minutes(1);

    fn task_datetime_arg(dt: DateTime<Local>) -> String {
      dt.format("%Y-%m-%dT%H:%M:%S%:z").to_string()
    }

    fn created_task_id(output: &std::process::Output) -> u64 {
      let stdout = String::from_utf8_lossy(&output.stdout);
      let re = Regex::new(r"Created task (?P<task_id>\d+)\.").unwrap();
      let caps = re.captures(&stdout).unwrap_or_else(|| panic!("unexpected `task add` output: {stdout}"));
      caps["task_id"].parse::<u64>().unwrap()
    }

    fn undo_history(times: usize) {
      for _ in 0..times {
        std::process::Command::new(task_exe())
          .arg("rc.confirmation=off")
          .arg("undo")
          .output()
          .unwrap();
      }
    }

    struct UndoGuard {
      undo_count: usize,
    }

    impl UndoGuard {
      fn new() -> Self {
        Self { undo_count: 0 }
      }

      fn push(&mut self) {
        self.undo_count += 1;
      }
    }

    impl Drop for UndoGuard {
      fn drop(&mut self) {
        undo_history(self.undo_count);
      }
    }

    let mut undo_guard = UndoGuard::new();

    let started_output = std::process::Command::new(task_exe())
      .arg("add")
      .arg(format!("entry:{}", task_datetime_arg(started_entry)))
      .arg(format!("start:{}", task_datetime_arg(started_start)))
      .arg(started_description)
      .output()
      .unwrap();
    assert!(started_output.status.success(), "{:?}", started_output);
    let started_task_id = created_task_id(&started_output);
    undo_guard.push();

    let completed_output = std::process::Command::new(task_exe())
      .arg("add")
      .arg(format!("entry:{}", task_datetime_arg(completed_entry)))
      .arg(completed_description)
      .output()
      .unwrap();
    assert!(completed_output.status.success(), "{:?}", completed_output);
    let completed_task_id = created_task_id(&completed_output);
    undo_guard.push();

    let modify_output = std::process::Command::new(task_exe())
      .arg("rc.confirmation=off")
      .arg(completed_task_id.to_string())
      .arg("modify")
      .arg("status:completed")
      .arg(format!("entry:{}", task_datetime_arg(completed_entry)))
      .arg(format!("end:{}", task_datetime_arg(completed_end)))
      .output()
      .unwrap();
    assert!(modify_output.status.success(), "{:?}", modify_output);
    undo_guard.push();

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.terminal_width = 80;
    app.terminal_height = 10;
    app.update_timesheet().unwrap();

    assert!(
      app.timesheet_data.contains("Wk  Date       Day ID       Action"),
      "{}",
      app.timesheet_data
    );
    assert!(app.timesheet_data.contains(&started_task_id.to_string()), "{}", app.timesheet_data);
    assert!(app.timesheet_data.contains("Started"), "{}", app.timesheet_data);
    assert!(app.timesheet_data.contains(started_description), "{}", app.timesheet_data);
    assert!(app.timesheet_data.contains("Completed"), "{}", app.timesheet_data);
    assert!(app.timesheet_data.contains(completed_description), "{}", app.timesheet_data);
    assert!(app.timesheet_line_count >= 3);
    assert_eq!(app.timesheet_scroll, 0);

    let backend = TestBackend::new(80, 10);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
      .draw(|f| {
        app.draw_timesheet(f, f.area());
      })
      .unwrap();

    let view = buffer_view(terminal.backend().buffer());
    assert!(view.contains(started_description), "{view}");
    assert!(view.contains(completed_description), "{view}");
  }

  // #[test]
  async fn test_draw_context_menu() {
    let mut expected = Buffer::with_lines(vec![
      "╭Context───────────────────────────────────────────────────────────────────────╮",
      "│Name       Description                                                  Active│",
      "│                                                                              │",
      "│• none                                                                  yes   │",
      "│  finance  +finance -private                                            no    │",
      "│  personal +personal -private                                           no    │",
      "│  work     -personal -private                                           no    │",
      "│                                                                              │",
      "│                                                                              │",
      "╰──────────────────────────────────────────────────────────────────────────────╯",
    ]);

    for i in 1..=7 {
      // Task
      expected[(i, 0)].set_style(Style::default().add_modifier(Modifier::BOLD));
    }

    for i in 1..=10 {
      // Task
      expected[(i, 1)].set_style(Style::default().add_modifier(Modifier::UNDERLINED));
    }

    for i in 12..=71 {
      // Task
      expected[(i, 1)].set_style(Style::default().add_modifier(Modifier::UNDERLINED));
    }

    for i in 73..=78 {
      // Task
      expected[(i, 1)].set_style(Style::default().add_modifier(Modifier::UNDERLINED));
    }

    for i in 1..=78 {
      // Task
      expected[(i, 3)].set_style(Style::default().add_modifier(Modifier::BOLD));
    }

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();

    app.mode = Mode::Tasks(Action::ContextMenu);
    app.task_report_next();
    app.update(true).await.unwrap();

    let backend = TestBackend::new(80, 10);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
      .draw(|f| {
        app.draw_context_menu(f, 100, 100);
        app.draw_context_menu(f, 100, 100);
      })
      .unwrap();

    assert_eq!(terminal.backend().size().unwrap(), expected.area.into());
    terminal.backend().assert_buffer(&expected);
  }

  // #[test]
  async fn test_graphemes() {
    dbg!("写作业".graphemes(true).count());
    dbg!(UnicodeWidthStr::width("写作业"));
    dbg!(UnicodeWidthStr::width("abc"));

    let mut app = TaskwarriorTui::new("next", false).await.unwrap();

    if let Some(task) = app.task_by_id(27) {
      let i = app.task_index_by_uuid(*task.uuid()).unwrap_or_default();
      app.current_selection = i;
      app.current_selection_id = None;
      app.current_selection_uuid = None;
    }
    app.update(true).await.unwrap();
    app.mode = Mode::Tasks(Action::Modify);
    match app.task_current() {
      Some(t) => {
        let s = format!("{} ", t.description());
        app.modify.update(&s, s.as_str().len(), &mut app.changes)
      }
      None => app.modify.update("", 0, &mut app.changes),
    }
    app.update(true).await.unwrap();

    dbg!(app.modify.as_str());
    dbg!(app.modify.as_str().len());
    dbg!(app.modify.graphemes(true).count());
    dbg!(app.modify.pos());
    let position = TaskwarriorTui::get_position(&app.modify);
    dbg!(position);
  }

  // #[test]
  async fn test_taskwarrior_tui_completion() {
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.handle_input(KeyCode::Char('z')).await.unwrap();
    app.mode = Mode::Tasks(Action::Add);
    app.update_completion_list();
    let input = "Wash car";
    for c in input.chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }
    app.handle_input(KeyCode::Ctrl('e')).await.unwrap();

    let input = " project:CO";
    for c in input.chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }

    app.mode = Mode::Tasks(Action::Add);
    app.update_completion_list();
    app.handle_input(KeyCode::Tab).await.unwrap();
    app.handle_input(KeyCode::Char('\n')).await.unwrap();
    let backend = TestBackend::new(80, 50);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
      .draw(|f| {
        app.draw(f);
        app.draw(f);
      })
      .unwrap();
    println!("{}", buffer_view(terminal.backend().buffer()));
  }

  #[tokio::test]
  async fn test_repo_completion_from_loft_directory() {
    // Repo completion reads one machine's checkouts, which a CI runner lacks.
    if !Path::new("/home/decoder/loft").is_dir() {
      eprintln!("skipping: /home/decoder/loft is not a directory");
      return;
    }
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();

    // Set up the app in Add mode
    app.handle_input(KeyCode::Char('a')).await.unwrap(); // Enter Add mode

    // Type the test input
    let input = "test task repo:";
    for c in input.chars() {
      app.handle_input(KeyCode::Char(c)).await.unwrap();
    }

    // Update completion list which should read from /home/decoder/loft
    app.update_completion_list();

    // Check that repo completions are populated
    let has_repo_completions = app.completion_list.helper.candidates.iter().any(|(context, _)| context == "repo");

    assert!(has_repo_completions, "Should have repo completions");

    // Check for some expected repositories from /home/decoder/loft
    let expected_repos = vec!["loft-prod", "vcluster", "admin-apis"];
    let completion_values: Vec<String> = app
      .completion_list
      .helper
      .candidates
      .iter()
      .filter(|(context, _)| context == "repo")
      .map(|(_, value)| value.clone())
      .collect();

    for expected_repo in expected_repos {
      assert!(
        completion_values.iter().any(|v| v == expected_repo),
        "Should have {} in repo completions, found: {:?}",
        expected_repo,
        completion_values
      );
    }

    // Ensure hidden directories (starting with .) are not included
    assert!(
      !completion_values.iter().any(|v| v.starts_with('.')),
      "Should not include hidden directories in completions"
    );
  }

  #[tokio::test]
  async fn test_repo_attribute_in_completion_list() {
    // Test that "repo:" is added to the attribute list for autocompletion
    let mut app = TaskwarriorTui::new("next", false).await.unwrap();
    app.mode = Mode::Tasks(Action::Add);
    app.update_completion_list();

    let has_repo_attribute = app
      .completion_list
      .helper
      .candidates
      .iter()
      .any(|(context, value)| context == "attribute" && value == "repo:");

    assert!(has_repo_attribute, "Should have 'repo:' in attribute completions");
  }
}
