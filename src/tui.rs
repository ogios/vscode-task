use std::{
    cmp::Reverse,
    io::{self, IsTerminal},
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use fuzzy_matcher::{FuzzyMatcher, skim::SkimMatcherV2};
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::{
        event::{
            self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture,
            EnableBracketedPaste, EnableFocusChange, EnableMouseCapture, Event, KeyCode, KeyEvent,
            KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        },
        execute,
    },
    layout::{Constraint, Layout, Margin, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{
    config::Workspace,
    jobs::{self, Job, JobEvent},
    logs::{Log, LogLayout, LogView, Search},
    pins::Pins,
    runner::{RunPlan, exit_code},
};

const FRAME_EVENTS: usize = 64;
const WHEEL_ROWS: isize = 3;
const MAX_INPUT_CHARS: usize = 256;
const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(500);

pub fn run(workspace: &Workspace) -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "TUI 需要交互终端，可用 list 查看任务或用 run 执行任务"
    );
    let mut app = App::new(workspace)?;
    let mut terminal = ratatui::try_init()?;
    let result = (|| {
        execute!(
            terminal.backend_mut(),
            EnableMouseCapture,
            EnableBracketedPaste,
            EnableFocusChange
        )?;
        let (send, receive) = mpsc::sync_channel(FRAME_EVENTS * 2);
        let input = send.clone();
        thread::spawn(move || {
            loop {
                let event = event::read();
                let failed = event.is_err();
                if input.send(Message::Input(event)).is_err() || failed {
                    break;
                }
            }
        });
        app.run(&mut terminal, &send, &receive)
    })();
    drop(app);
    let disable = execute!(
        terminal.backend_mut(),
        DisableFocusChange,
        DisableBracketedPaste,
        DisableMouseCapture
    );
    let restore = ratatui::try_restore();
    result
        .and(disable.map_err(Into::into))
        .and(restore.map_err(Into::into))
}

enum Message {
    Input(io::Result<Event>),
    Job(usize, JobEvent),
}

#[derive(Clone, Copy, PartialEq)]
enum Pane {
    Tasks,
    Log,
}

#[derive(Clone, Copy)]
enum Action {
    Focus,
    Run,
    Stop,
    Pin,
    Filter,
    Info,
    Search,
    Select,
    Copy,
}

struct Entry<'a> {
    label: &'a str,
    folded: String,
    pinned: bool,
    run: Execution,
}

#[derive(Default)]
struct TaskInfo {
    text: String,
    top: usize,
    left: usize,
    height: usize,
}

#[derive(Default)]
struct Execution {
    job: Option<Job>,
    outcome: Option<Outcome>,
    log: Log,
    layout: LogLayout,
    view: LogView,
    search: Option<Search>,
}

enum Outcome {
    Exited(i32),
    Stopped,
    Error(String),
}

impl Execution {
    fn state(&self) -> (&'static str, String, Color) {
        match (&self.job, &self.outcome) {
            (Some(job), _) if job.stopping => ("■", "停止中".into(), Color::Yellow),
            (Some(_), _) => ("▶", "运行中".into(), Color::Green),
            (None, Some(Outcome::Exited(0))) => ("✓", "成功".into(), Color::Green),
            (None, Some(Outcome::Exited(code))) => ("!", format!("失败 {code}"), Color::Red),
            (None, Some(Outcome::Stopped)) => ("·", "已停止".into(), Color::DarkGray),
            (None, Some(Outcome::Error(_))) => ("!", "失败".into(), Color::Red),
            (None, None) => ("·", "待运行".into(), Color::DarkGray),
        }
    }
}

enum Prompt {
    Filter {
        prior: Option<usize>,
    },
    Search {
        task: usize,
        original: LogView,
        preview: Option<Search>,
    },
}

#[derive(Default)]
struct Editor {
    text: Vec<char>,
    caret: usize,
}

impl Editor {
    fn new(value: &str) -> Self {
        let text: Vec<_> = value.chars().collect();
        let caret = text.len();
        Self { text, caret }
    }

    fn value(&self) -> String {
        self.text.iter().collect()
    }

    fn insert(&mut self, value: impl Iterator<Item = char>) {
        for ch in value
            .filter(|ch| !ch.is_control())
            .take(MAX_INPUT_CHARS.saturating_sub(self.text.len()))
        {
            self.text.insert(self.caret, ch);
            self.caret += 1;
        }
    }

    fn width(&self, range: std::ops::Range<usize>) -> usize {
        self.text[range].iter().filter_map(|ch| ch.width()).sum()
    }
}

#[derive(Default)]
struct Screen {
    tasks: Rect,
    log: Rect,
    task_title: Rect,
    controls: Vec<(Rect, Action)>,
}

struct App<'a> {
    workspace: &'a Workspace,
    pins: Pins,
    entries: Vec<Entry<'a>>,
    visible: Vec<usize>,
    selected: Option<usize>,
    task_top: usize,
    pane: Pane,
    matcher: SkimMatcherV2,
    applied_filter: String,
    prompt: Option<Prompt>,
    info: Option<TaskInfo>,
    editor: Editor,
    screen: Screen,
    notify: String,
    awaiting_g: bool,
    drag_from: Option<usize>,
    hover: Option<Position>,
    last_task_click: Option<(usize, Instant)>,
}

impl<'a> App<'a> {
    fn new(workspace: &'a Workspace) -> Result<Self> {
        let pins = Pins::new(&workspace.root)?;
        let entries = workspace
            .config
            .tasks
            .iter()
            .filter_map(|task| task.label.as_deref())
            .map(|label| {
                Ok(Entry {
                    label,
                    folded: label.to_lowercase(),
                    pinned: pins.contains(label)?,
                    run: Execution::default(),
                })
            })
            .collect::<Result<_>>()?;
        let mut app = Self {
            workspace,
            pins,
            entries,
            visible: Vec::new(),
            selected: None,
            task_top: 0,
            pane: Pane::Tasks,
            matcher: SkimMatcherV2::default().respect_case(),
            applied_filter: String::new(),
            prompt: None,
            info: None,
            editor: Editor::default(),
            screen: Screen::default(),
            notify: String::new(),
            awaiting_g: false,
            drag_from: None,
            hover: None,
            last_task_click: None,
        };
        app.filter_tasks(None);
        Ok(app)
    }

    fn run(
        &mut self,
        terminal: &mut DefaultTerminal,
        send: &SyncSender<Message>,
        receive: &Receiver<Message>,
    ) -> Result<()> {
        loop {
            terminal.draw(|frame| self.draw(frame))?;
            let first = receive.recv()?;
            for message in std::iter::once(first).chain(receive.try_iter().take(FRAME_EVENTS - 1)) {
                if !self.handle(message, send, terminal)? {
                    return Ok(());
                }
            }
        }
    }

    fn handle(
        &mut self,
        message: Message,
        send: &SyncSender<Message>,
        terminal: &mut DefaultTerminal,
    ) -> Result<bool> {
        match message {
            Message::Job(task, event) => self.update_job(task, event),
            Message::Input(event) => match event? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    self.hover = None;
                    self.last_task_click = None;
                    return Ok(self.key(key, send, terminal));
                }
                Event::Mouse(mouse) => self.mouse(mouse, send, terminal),
                Event::FocusLost | Event::Resize(_, _) => self.hover = None,
                Event::Paste(text) if self.prompt.is_some() => {
                    self.editor.insert(text.chars());
                    self.update_prompt();
                }
                _ => (),
            },
        }
        Ok(true)
    }

    fn key(
        &mut self,
        key: KeyEvent,
        send: &SyncSender<Message>,
        terminal: &mut DefaultTerminal,
    ) -> bool {
        if let Some(info) = &mut self.info {
            let half_page = (info.height / 2).max(1);
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                KeyCode::Esc | KeyCode::Char('i' | 'q') => self.info = None,
                KeyCode::Char('d') if ctrl => info.top += half_page,
                KeyCode::Char('u') if ctrl => info.top = info.top.saturating_sub(half_page),
                KeyCode::Char('j') | KeyCode::Down => info.top += 1,
                KeyCode::Char('k') | KeyCode::Up => info.top = info.top.saturating_sub(1),
                KeyCode::Home => info.top = 0,
                KeyCode::End => info.top = info.text.lines().count(),
                KeyCode::Left => info.left = info.left.saturating_sub(4),
                KeyCode::Right => info.left += 4,
                _ => (),
            }
            return true;
        }
        if self.prompt.is_some() {
            self.edit_key(key);
            return true;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if !ctrl && key.code == KeyCode::Char('g') {
            if std::mem::take(&mut self.awaiting_g) {
                self.jump_edge(false);
            } else {
                self.awaiting_g = true;
            }
            return true;
        }
        self.awaiting_g = false;
        self.notify.clear();
        if ctrl {
            match key.code {
                KeyCode::Char('d') => self.move_cursor(self.half_page()),
                KeyCode::Char('u') => self.move_cursor(-self.half_page()),
                KeyCode::Char('c') => return self.quit(false),
                _ => (),
            }
            return true;
        }
        match key.code {
            KeyCode::Char('q') => return self.quit(false),
            KeyCode::Char('Q') => return self.quit(true),
            KeyCode::Char('j') | KeyCode::Down => self.move_cursor(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_cursor(-1),
            KeyCode::PageDown => self.move_cursor(self.half_page()),
            KeyCode::PageUp => self.move_cursor(-self.half_page()),
            KeyCode::Char('h') => self.pane = Pane::Tasks,
            KeyCode::Char('l') => self.pane = Pane::Log,
            KeyCode::Tab | KeyCode::BackTab => self.action(Action::Focus, send, terminal),
            KeyCode::Char('G') | KeyCode::End => self.jump_edge(true),
            KeyCode::Home => self.jump_edge(false),
            KeyCode::Enter if self.pane == Pane::Tasks => self.action(Action::Run, send, terminal),
            KeyCode::Char('x') => self.action(Action::Stop, send, terminal),
            KeyCode::Char('p') => self.action(Action::Pin, send, terminal),
            KeyCode::Char('f') => self.action(Action::Filter, send, terminal),
            KeyCode::Char('i') => self.action(Action::Info, send, terminal),
            KeyCode::Char('/') if self.pane == Pane::Log => {
                self.action(Action::Search, send, terminal)
            }
            KeyCode::Char('v') if self.pane == Pane::Log => {
                self.action(Action::Select, send, terminal)
            }
            KeyCode::Char('y') if self.pane == Pane::Log => {
                self.action(Action::Copy, send, terminal)
            }
            KeyCode::Char('n') if self.pane == Pane::Log => self.repeat_search(true),
            KeyCode::Char('N') if self.pane == Pane::Log => self.repeat_search(false),
            KeyCode::Esc if self.pane == Pane::Tasks => {
                self.applied_filter.clear();
                self.filter_tasks(self.selected);
            }
            KeyCode::Esc => {
                if let Some(task) = self.selected {
                    self.entries[task].run.view.anchor = None;
                }
            }
            _ => (),
        }
        true
    }

    fn quit(&mut self, force: bool) -> bool {
        if force || self.entries.iter().all(|entry| entry.run.job.is_none()) {
            return false;
        }
        self.notify = "任务仍在运行 · Q 停止所有任务并退出".into();
        true
    }

    fn action(
        &mut self,
        action: Action,
        send: &SyncSender<Message>,
        terminal: &mut DefaultTerminal,
    ) {
        self.notify.clear();
        if matches!(action, Action::Focus) {
            self.pane = if self.pane == Pane::Tasks {
                Pane::Log
            } else {
                Pane::Tasks
            };
            return;
        }
        if matches!(action, Action::Filter) {
            self.pane = Pane::Tasks;
            self.prompt = Some(Prompt::Filter {
                prior: self.selected,
            });
            self.editor = Editor::new(&self.applied_filter);
            return;
        }
        let Some(task) = self.selected else { return };
        match action {
            Action::Run => self.start(task, send),
            Action::Info => {
                let label = self.entries[task].label;
                let text = match RunPlan::new(self.workspace, label) {
                    Ok(plan) => plan.details(),
                    Err(error) => format!("{label}\n\n无法解析执行计划\n{error:#}"),
                };
                self.info = Some(TaskInfo {
                    text,
                    ..TaskInfo::default()
                });
            }
            Action::Stop => self.stop(task),
            Action::Pin => {
                let entry = &mut self.entries[task];
                let pinned = !entry.pinned;
                match self.pins.set(entry.label, pinned) {
                    Ok(()) => {
                        entry.pinned = pinned;
                        self.filter_tasks(Some(task));
                    }
                    Err(error) => self.notify = format!("{error:#}"),
                }
            }
            Action::Search => {
                self.pane = Pane::Log;
                self.prompt = Some(Prompt::Search {
                    task,
                    original: self.entries[task].run.view,
                    preview: None,
                });
                self.editor = Editor::default();
            }
            Action::Select => {
                self.pane = Pane::Log;
                let run = &mut self.entries[task].run;
                if run.log.row(run.view.row).is_some() {
                    run.view.follow = false;
                    run.view.anchor = if run.view.anchor.is_some() {
                        None
                    } else {
                        Some(run.view.row)
                    };
                }
            }
            Action::Copy => {
                let run = &self.entries[task].run;
                if run.log.row(run.view.row).is_some() {
                    let range = run.view.selection();
                    let count = range.end() - range.start() + 1;
                    let text = run.log.copy(range);
                    self.notify = match jobs::copy_text(&text, terminal.backend_mut()) {
                        Ok(()) => format!("已发送 {count} 行到剪贴板"),
                        Err(error) => format!("无法复制日志: {error}"),
                    };
                }
            }
            Action::Focus | Action::Filter => unreachable!(),
        }
    }

    fn start(&mut self, task: usize, send: &SyncSender<Message>) {
        let entry = &mut self.entries[task];
        if entry.run.job.is_some() {
            return;
        }
        let send = send.clone();
        let started = Job::start(self.workspace, entry.label, move |event| {
            send.send(Message::Job(task, event)).is_ok()
        });
        entry.run = match started {
            Ok(job) => Execution {
                job: Some(job),
                ..Execution::default()
            },
            Err(error) => Execution {
                outcome: Some(Outcome::Error(format!("{error:#}"))),
                ..Execution::default()
            },
        };
    }

    fn stop(&mut self, task: usize) {
        let run = &mut self.entries[task].run;
        if let Some(job) = &mut run.job {
            match job.stop() {
                Ok(true) => run.view.follow = true,
                Ok(false) => (),
                Err(error) => self.notify = format!("{error:#}"),
            }
        }
    }

    fn update_job(&mut self, task: usize, event: JobEvent) {
        let run = &mut self.entries[task].run;
        match event {
            JobEvent::Output(spans) => {
                let mut changed = run.log.end();
                for span in spans {
                    changed = changed.min(run.log.append(&span.text, span.style));
                }
                run.layout.refresh(&run.log, changed);
                if let Some(search) = &mut run.search {
                    search.refresh(&run.log, changed);
                }
                if let Some(Prompt::Search {
                    task: editing,
                    preview: Some(search),
                    ..
                }) = &mut self.prompt
                    && *editing == task
                {
                    search.refresh(&run.log, changed);
                }
            }
            JobEvent::Finished(result) => {
                let stopping = run.job.take().is_some_and(|job| job.stopping);
                run.outcome = Some(match result {
                    Ok(_) if stopping => Outcome::Stopped,
                    Ok(status) => Outcome::Exited(exit_code(status)),
                    Err(error) => Outcome::Error(error.to_string()),
                });
            }
        }
    }

    fn half_page(&self) -> isize {
        let height = if self.pane == Pane::Tasks {
            self.screen.tasks.height
        } else {
            self.screen.log.height
        };
        (height as isize / 2).max(1)
    }

    fn move_cursor(&mut self, delta: isize) {
        self.notify.clear();
        if self.pane == Pane::Tasks {
            if let Some(index) = self.task_index() {
                let index = index
                    .saturating_add_signed(delta)
                    .min(self.visible.len() - 1);
                self.selected = Some(self.visible[index]);
            }
        } else if let Some(task) = self.selected {
            let run = &mut self.entries[task].run;
            let position = run.layout.index((run.view.row, run.view.column));
            let next = position
                .saturating_add_signed(delta)
                .min(run.layout.len().saturating_sub(1));
            if let Some(line) = run.layout.line(next) {
                (run.view.row, run.view.column) = line.position();
                run.view.follow = false;
                run.view
                    .adjust(&run.layout, self.screen.log.height as usize);
            }
        }
    }

    fn jump_edge(&mut self, last: bool) {
        self.notify.clear();
        if self.pane == Pane::Tasks {
            self.selected = if last {
                self.visible.last()
            } else {
                self.visible.first()
            }
            .copied();
        } else if let Some(task) = self.selected {
            let run = &mut self.entries[task].run;
            run.view.row = run.log.first();
            run.view.column = 0;
            run.view.follow = last;
            run.view
                .adjust(&run.layout, self.screen.log.height as usize);
        }
    }

    fn task_index(&self) -> Option<usize> {
        let task = self.selected?;
        self.visible.iter().position(|&index| index == task)
    }

    fn filter_tasks(&mut self, prefer: Option<usize>) {
        let query = if matches!(self.prompt, Some(Prompt::Filter { .. })) {
            self.editor.value().to_lowercase()
        } else {
            self.applied_filter.to_lowercase()
        };
        let terms: Vec<_> = query.split_whitespace().collect();
        let mut matches: Vec<_> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let score = task_score(&self.matcher, &entry.folded, &terms)?;
                Some((!entry.pinned, Reverse(score), index))
            })
            .collect();
        matches.sort_unstable();
        self.visible.clear();
        self.visible
            .extend(matches.into_iter().map(|(_, _, index)| index));
        self.selected = prefer
            .filter(|index| self.visible.contains(index))
            .or_else(|| self.selected.filter(|index| self.visible.contains(index)))
            .or_else(|| self.visible.first().copied());
    }

    fn edit_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.finish_prompt(false),
            KeyCode::Char('c') if ctrl => self.finish_prompt(false),
            KeyCode::Enter => self.finish_prompt(true),
            KeyCode::Home => self.editor.caret = 0,
            KeyCode::End => self.editor.caret = self.editor.text.len(),
            KeyCode::Left => self.editor.caret = self.editor.caret.saturating_sub(1),
            KeyCode::Right => {
                self.editor.caret = (self.editor.caret + 1).min(self.editor.text.len())
            }
            KeyCode::Backspace if self.editor.caret > 0 => {
                self.editor.caret -= 1;
                self.editor.text.remove(self.editor.caret);
                self.update_prompt();
            }
            KeyCode::Delete if self.editor.caret < self.editor.text.len() => {
                self.editor.text.remove(self.editor.caret);
                self.update_prompt();
            }
            KeyCode::Char('u') if ctrl => {
                self.editor.text.drain(..self.editor.caret);
                self.editor.caret = 0;
                self.update_prompt();
            }
            KeyCode::Char(ch)
                if !ctrl
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::ALT | KeyModifiers::SUPER) =>
            {
                self.editor.insert(std::iter::once(ch));
                self.update_prompt();
            }
            _ => (),
        }
    }

    fn update_prompt(&mut self) {
        self.notify.clear();
        match &mut self.prompt {
            Some(Prompt::Filter { prior }) => {
                let prior = *prior;
                self.filter_tasks(prior);
            }
            Some(Prompt::Search {
                task,
                original,
                preview,
            }) => {
                let run = &mut self.entries[*task].run;
                let query = self.editor.value();
                run.view = *original;
                *preview = None;
                if !query.is_empty() {
                    match Search::new(query, &run.log) {
                        Ok(search) => {
                            if !jump_match(&mut run.view, &search, true) {
                                self.notify = "未找到匹配".into();
                            }
                            *preview = Some(search);
                        }
                        Err(_) => self.notify = "搜索表达式有误".into(),
                    }
                }
            }
            None => (),
        }
    }

    fn finish_prompt(&mut self, apply: bool) {
        self.notify.clear();
        match self.prompt.take() {
            Some(Prompt::Filter { prior }) => {
                if apply {
                    self.applied_filter = self.editor.value().trim().to_owned();
                }
                self.filter_tasks(if apply { self.selected } else { prior });
            }
            Some(Prompt::Search {
                task,
                original,
                preview,
            }) => {
                let run = &mut self.entries[task].run;
                run.view = original;
                if apply {
                    if let Some(search) = preview {
                        run.search = Some(search);
                    } else if !self.editor.text.is_empty() {
                        self.notify = "搜索表达式有误".into();
                        self.prompt = Some(Prompt::Search {
                            task,
                            original,
                            preview: None,
                        });
                        return;
                    }
                    self.repeat_search(true);
                }
            }
            None => (),
        }
    }

    fn repeat_search(&mut self, forward: bool) {
        if let Some(task) = self.selected {
            let run = &mut self.entries[task].run;
            if let Some(search) = &run.search
                && !jump_match(&mut run.view, search, forward)
            {
                self.notify = "未找到匹配".into();
            }
        }
    }

    fn mouse(
        &mut self,
        mouse: MouseEvent,
        send: &SyncSender<Message>,
        terminal: &mut DefaultTerminal,
    ) {
        let at = Position::new(mouse.column, mouse.row);
        self.hover = Some(at);
        if let Some(info) = &mut self.info {
            match mouse.kind {
                MouseEventKind::ScrollUp => info.top = info.top.saturating_sub(WHEEL_ROWS as usize),
                MouseEventKind::ScrollDown => info.top += WHEEL_ROWS as usize,
                _ => (),
            }
            return;
        }
        if self.prompt.is_some() {
            return;
        }
        if matches!(mouse.kind, MouseEventKind::Moved) {
            return;
        }
        self.awaiting_g = false;
        let in_tasks = self.screen.tasks.contains(at);
        let in_log = self.screen.log.contains(at);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.drag_from = None;
                if let Some((_, action)) = self
                    .screen
                    .controls
                    .iter()
                    .find(|(rect, _)| rect.contains(at))
                {
                    self.last_task_click = None;
                    self.action(*action, send, terminal);
                } else if self.screen.task_title.contains(at) {
                    self.last_task_click = None;
                    self.action(Action::Filter, send, terminal);
                } else if in_tasks {
                    self.pane = Pane::Tasks;
                    if let Some(task) = self.task_at(mouse.row) {
                        self.selected = Some(task);
                        self.notify.clear();
                        if self.register_task_click(task, Instant::now()) {
                            self.start(task, send);
                        }
                    } else {
                        self.last_task_click = None;
                    }
                } else if in_log && let Some(task) = self.selected {
                    self.last_task_click = None;
                    self.pane = Pane::Log;
                    self.notify.clear();
                    let run = &mut self.entries[task].run;
                    let index =
                        run.layout.index(run.view.top) + (mouse.row - self.screen.log.y) as usize;
                    run.view.anchor = None;
                    if let Some(line) = run.layout.line(index) {
                        (run.view.row, run.view.column) = line.position();
                        run.view.follow = false;
                        self.drag_from = Some(line.row);
                    }
                } else {
                    self.last_task_click = None;
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                self.drag_from = None;
                self.last_task_click = None;
                if in_tasks {
                    self.pane = Pane::Tasks;
                    if let Some(task) = self.task_at(mouse.row) {
                        self.selected = Some(task);
                        self.notify.clear();
                        self.stop(task);
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if in_log => {
                self.last_task_click = None;
                if let (Some(anchor), Some(task)) = (self.drag_from, self.selected) {
                    let run = &mut self.entries[task].run;
                    let index =
                        run.layout.index(run.view.top) + (mouse.row - self.screen.log.y) as usize;
                    if let Some(line) = run.layout.line(index) {
                        run.view.anchor = Some(anchor);
                        (run.view.row, run.view.column) = line.position();
                    }
                }
            }
            MouseEventKind::Up(MouseButton::Left) => self.drag_from = None,
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp if in_tasks || in_log => {
                self.last_task_click = None;
                self.pane = if in_tasks { Pane::Tasks } else { Pane::Log };
                self.move_cursor(if mouse.kind == MouseEventKind::ScrollDown {
                    WHEEL_ROWS
                } else {
                    -WHEEL_ROWS
                });
            }
            _ => (),
        }
    }

    fn is_hovered(&self, rect: Rect) -> bool {
        self.info.is_none()
            && self.prompt.is_none()
            && self.hover.is_some_and(|at| rect.contains(at))
    }

    fn task_at(&self, row: u16) -> Option<usize> {
        let offset = row.checked_sub(self.screen.tasks.y)? as usize;
        if offset >= self.screen.tasks.height as usize {
            return None;
        }
        self.visible.get(self.task_top + offset).copied()
    }

    fn register_task_click(&mut self, task: usize, now: Instant) -> bool {
        if let Some((prev_task, prev_at)) = self.last_task_click
            && prev_task == task
            && now.saturating_duration_since(prev_at) <= DOUBLE_CLICK_WINDOW
        {
            self.last_task_click = None;
            return true;
        }
        self.last_task_click = Some((task, now));
        false
    }
}

fn task_score(matcher: &SkimMatcherV2, name: &str, terms: &[&str]) -> Option<i64> {
    terms.iter().try_fold(0, |score, term| {
        Some(score + matcher.fuzzy_match(name, term)?)
    })
}

fn jump_match(view: &mut LogView, search: &Search, forward: bool) -> bool {
    let Some(hit) = search.next(*view, forward) else {
        return false;
    };
    view.row = hit.row;
    view.column = hit.start;
    view.follow = false;
    true
}

impl App<'_> {
    fn draw(&mut self, frame: &mut Frame<'_>) {
        let [header, body, status, controls] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(2),
        ])
        .areas(frame.area());
        let task_width = (body.width / 3)
            .clamp(18, 42)
            .min(body.width.saturating_sub(12));
        let [tasks, logs] =
            Layout::horizontal([Constraint::Length(task_width), Constraint::Fill(1)]).areas(body);

        let running = self
            .entries
            .iter()
            .filter(|entry| entry.run.job.is_some())
            .count();
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    " vscode-task  ",
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{running} 个运行中  "),
                    Style::default().fg(Color::Green),
                ),
                Span::raw(self.workspace.root.to_string_lossy()),
            ])),
            header,
        );

        let task_title_rect = Rect::new(tasks.x, tasks.y, tasks.width, tasks.height.min(1));
        let task_title = if self.applied_filter.is_empty() {
            " 任务 · f 筛选 ".into()
        } else {
            format!(" 任务 · f {} ", self.applied_filter)
        };
        let task_title = if self.is_hovered(task_title_rect) {
            Line::styled(
                task_title,
                Style::default().bg(Color::Rgb(41, 66, 62)).fg(Color::White),
            )
        } else {
            Line::raw(task_title)
        };
        let tasks_block = Block::bordered()
            .title(task_title)
            .border_style(border(self.pane == Pane::Tasks));
        let mut task_area = tasks_block.inner(tasks);
        frame.render_widget(tasks_block, tasks);
        self.screen.task_title = task_title_rect;

        let log_title = match self.selected.map(|task| &self.entries[task]) {
            Some(entry) => {
                let (_, state, _) = entry.run.state();
                let following = if entry.run.view.follow {
                    " · ↓ 跟随"
                } else {
                    ""
                };
                let suffix = format!(" · {state}{following} ");
                let label_width = (logs.width as usize).saturating_sub(suffix.width() + 3);
                format!(" {}{suffix}", fit_width(entry.label, label_width))
            }
            None => " 日志 ".into(),
        };
        let log_block = Block::bordered()
            .title(log_title)
            .border_style(border(self.pane == Pane::Log));
        let mut log_area = log_block.inner(logs);
        frame.render_widget(log_block, logs);

        match &self.prompt {
            Some(Prompt::Filter { .. }) if task_area.height > 0 => {
                let prompt = Rect::new(task_area.x, task_area.y, task_area.width, 1);
                self.draw_prompt(frame, prompt, " f ");
                task_area.y += 1;
                task_area.height -= 1;
            }
            Some(Prompt::Search { .. }) if log_area.height > 0 => {
                log_area.height -= 1;
                let prompt = Rect::new(log_area.x, log_area.bottom(), log_area.width, 1);
                self.draw_prompt(frame, prompt, " / ");
            }
            _ => (),
        }

        self.screen.tasks = task_area;
        self.screen.log = log_area;
        self.draw_tasks(frame, task_area);
        if let Some(task) = self.selected {
            let run = &mut self.entries[task].run;
            // 固定右侧滚动条的空间，避免新日志让折行宽度改变。
            let content = Rect::new(
                log_area.x,
                log_area.y,
                log_area.width.saturating_sub(1),
                log_area.height,
            );
            let gutter =
                (run.log.end().to_string().len() as u16 + 3).min(content.width.saturating_sub(1));
            run.layout
                .reflow(&run.log, (content.width - gutter) as usize);
            run.view.adjust(&run.layout, log_area.height as usize);
            draw_scrollbar(
                frame,
                log_area,
                run.layout.len(),
                run.layout.index(run.view.top),
            );
            self.screen.log = content;
            self.draw_log(frame, content, gutter, task);
        }
        self.draw_status(frame, status);
        self.draw_controls(frame, controls);
        if let Some(info) = &mut self.info {
            draw_task_info(frame, info);
        }
    }

    fn draw_tasks(&mut self, frame: &mut Frame<'_>, area: Rect) {
        if area.is_empty() {
            return;
        }
        if self.visible.is_empty() {
            let text = if self.entries.is_empty() {
                " 没有任务"
            } else {
                " 没有匹配的任务"
            };
            frame.render_widget(
                Paragraph::new(text).style(Style::default().fg(Color::DarkGray)),
                area,
            );
            return;
        }
        let height = area.height as usize;
        if let Some(index) = self.task_index() {
            self.task_top = self
                .task_top
                .max((index + 1).saturating_sub(height))
                .min(index);
        }
        self.task_top = self.task_top.min(self.visible.len().saturating_sub(height));
        let area = draw_scrollbar(frame, area, self.visible.len(), self.task_top);
        self.screen.tasks = area;

        for (row, &index) in self
            .visible
            .iter()
            .skip(self.task_top)
            .take(height)
            .enumerate()
        {
            let rect = Rect::new(area.x, area.y + row as u16, area.width, 1);
            let entry = &self.entries[index];
            let (icon, _, state_color) = entry.run.state();
            let current = self.selected == Some(index);
            let hovered = self.is_hovered(rect);
            let bg = match (current, hovered, self.pane == Pane::Tasks) {
                (true, true, true) => Some(Color::Rgb(52, 84, 79)),
                (true, false, true) => Some(Color::Rgb(41, 66, 62)),
                (true, true, false) => Some(Color::Rgb(52, 65, 61)),
                (true, false, false) => Some(Color::Rgb(41, 50, 47)),
                (false, true, _) => Some(Color::Rgb(46, 56, 58)),
                (false, false, _) => None,
            };
            if let Some(bg) = bg {
                frame
                    .buffer_mut()
                    .set_style(rect, Style::default().bg(bg).fg(Color::White));
            }
            let label = if entry.pinned { "★" } else { " " };
            let line = Line::from(vec![
                Span::raw(if current { "› " } else { "  " }),
                Span::styled(label, Style::default().fg(Color::LightCyan)),
                Span::raw(" "),
                Span::styled(icon, Style::default().fg(state_color)),
                Span::raw(" "),
                Span::raw(entry.label),
            ]);
            frame.render_widget(Paragraph::new(line), rect);
        }
    }

    fn draw_log(&self, frame: &mut Frame<'_>, area: Rect, gutter_width: u16, task: usize) {
        let run = &self.entries[task].run;
        if area.is_empty() {
            return;
        }
        if run.log.first() == run.log.end() {
            let message = match &run.outcome {
                Some(Outcome::Error(error)) => error.as_str(),
                _ => "任务还没有输出",
            };
            frame.render_widget(
                Paragraph::new(format!(" {message}")).style(Style::default().fg(Color::DarkGray)),
                area,
            );
            return;
        }

        let search = self.search(task);
        let selected = run.view.anchor.map(|_| run.view.selection());
        let top = run.layout.index(run.view.top);
        let cursor = run.layout.index((run.view.row, run.view.column));
        for offset in 0..area.height {
            let index = top + offset as usize;
            let Some(line) = run.layout.line(index) else {
                break;
            };
            let text = run.log.line(line.row).unwrap();
            let y = area.y + offset;
            let is_cursor = self.pane == Pane::Log && index == cursor;
            let in_selection = selected
                .as_ref()
                .is_some_and(|range| range.contains(&line.row));
            let selection_style = if in_selection {
                Style::default().bg(Color::Rgb(38, 66, 94))
            } else {
                Style::default()
            };
            if in_selection {
                frame.buffer_mut().set_style(
                    Rect::new(area.x, y, area.width, 1),
                    selection_style.fg(Color::White),
                );
            }
            let number = if line.start == 0 {
                (line.row + 1).to_string()
            } else {
                String::new()
            };
            let gutter = format!(
                "{}{:>width$} ",
                if is_cursor { "▎" } else { " " },
                number,
                width = gutter_width.saturating_sub(2) as usize
            );
            let gutter = Paragraph::new(gutter).style(Style::default().fg(if is_cursor {
                Color::LightCyan
            } else {
                Color::DarkGray
            }));
            frame.render_widget(gutter, Rect::new(area.x, y, gutter_width, 1));

            let mut spans = Vec::new();
            let mut add_spans = |range, overlay| {
                spans.extend(text.styled(range).map(|(text, original)| {
                    log_span(text, original.patch(selection_style).patch(overlay))
                }));
            };
            let mut start = line.start;
            if let Some(search) = search {
                for hit in search.on_row(line.row) {
                    let hit_start = hit.start.max(line.start);
                    let hit_end = hit.end.min(line.end);
                    if hit_start >= hit_end {
                        continue;
                    }
                    add_spans(start..hit_start, Style::default());
                    let active = hit.row == run.view.row && hit.start == run.view.column;
                    let style = if active {
                        Style::default()
                            .bg(Color::LightYellow)
                            .fg(Color::Black)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                            .bg(Color::Rgb(109, 79, 23))
                            .fg(Color::White)
                    };
                    add_spans(hit_start..hit_end, style);
                    start = hit_end;
                }
            }
            add_spans(start..line.end, Style::default());
            let content = Rect::new(area.x + gutter_width, y, area.width - gutter_width, 1);
            frame.render_widget(Paragraph::new(Line::from(spans)), content);
        }
    }

    fn search(&self, task: usize) -> Option<&Search> {
        match &self.prompt {
            Some(Prompt::Search {
                task: editing,
                preview,
                ..
            }) if *editing == task => preview.as_ref(),
            _ => self.entries[task].run.search.as_ref(),
        }
    }

    fn draw_status(&self, frame: &mut Frame<'_>, area: Rect) {
        let mut messages = Vec::new();
        if let Some(task) = self.selected {
            let view = self.entries[task].run.view;
            if let Some(search) = self.search(task) {
                let (index, total) = search.location(view);
                let suffix = format!(" · {index}/{total}");
                let width = (area.width as usize).saturating_sub(suffix.width() + 2);
                messages.push(format!("/{}{suffix}", fit_width(&search.query, width)));
            }
            if view.anchor.is_some() {
                let selection = view.selection();
                messages.push(format!(
                    "选中 {} 行 · y 复制",
                    selection.end() - selection.start() + 1
                ));
            }
        }
        if self.prompt.is_some() {
            messages.push("Enter 应用 · Esc 取消".into());
        }
        if !self.notify.is_empty() {
            messages.push(self.notify.clone());
        }
        frame.render_widget(
            Paragraph::new(format!(" {}", messages.join("  │  ")))
                .style(Style::default().fg(Color::LightCyan)),
            area,
        );
    }

    fn draw_prompt(&self, frame: &mut Frame<'_>, area: Rect, label: &str) {
        let available = (area.width as usize).saturating_sub(label.width());
        if available == 0 {
            return;
        }
        let mut start = 0;
        while start < self.editor.caret && self.editor.width(start..self.editor.caret) >= available
        {
            start += 1;
        }
        let caret_x = label.width() + self.editor.width(start..self.editor.caret);
        let text: String = self.editor.text[start..].iter().collect();
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(label, Style::default().fg(Color::LightCyan)),
                Span::raw(text),
            ])),
            area,
        );
        frame.set_cursor_position(Position::new(area.x + caret_x as u16, area.y));
    }

    fn draw_controls(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let groups: [&[(&str, Action)]; 2] = [
            &[
                ("↵ 运行", Action::Run),
                ("x 停止", Action::Stop),
                ("p 置顶", Action::Pin),
                ("f 筛选", Action::Filter),
                ("i 详情", Action::Info),
            ],
            &[
                ("h/l 切换栏", Action::Focus),
                ("/ 搜索", Action::Search),
                ("v 选行", Action::Select),
                ("y 复制", Action::Copy),
            ],
        ];
        let hints = [
            "  j/k 移动 · Ctrl+U/D 半页",
            "  n/N 跳转 · gg/G 首尾 · q 退出",
        ];
        self.screen.controls.clear();
        for (row, group) in groups.iter().take(area.height as usize).enumerate() {
            let y = area.y + row as u16;
            let mut x = area.x;
            for &(label, action) in *group {
                let width = (label.width() as u16 + 2).min(area.right().saturating_sub(x));
                if width == 0 {
                    break;
                }
                let button = Rect::new(x, y, width, 1);
                let style = if self.is_hovered(button) {
                    Style::default().bg(Color::Rgb(41, 66, 62)).fg(Color::White)
                } else {
                    Style::default()
                };
                frame.render_widget(Paragraph::new(format!(" {label}")).style(style), button);
                self.screen.controls.push((button, action));
                x += width;
            }
            frame.render_widget(
                Paragraph::new(hints[row]).style(Style::default().fg(Color::DarkGray)),
                Rect::new(x, y, area.right().saturating_sub(x), 1),
            );
        }
    }
}

fn draw_task_info(frame: &mut Frame<'_>, info: &mut TaskInfo) {
    let screen = frame.area();
    let area = screen.inner(Margin {
        horizontal: screen.width / 12,
        vertical: screen.height / 8,
    });
    let block = Block::bordered()
        .title(" 任务详情 ")
        .title_bottom(" Esc 返回 · j/k 滚动 · ←/→ 横向 ")
        .border_style(border(true));
    let body = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    if body.is_empty() {
        return;
    }

    info.height = body.height as usize;
    let rows = info.text.lines().count();
    info.top = info.top.min(rows.saturating_sub(info.height));
    let body = draw_scrollbar(frame, body, rows, info.top);
    let width = info
        .text
        .lines()
        .map(UnicodeWidthStr::width)
        .max()
        .unwrap_or(0);
    info.left = info.left.min(width.saturating_sub(body.width as usize));
    let lines: Vec<_> = info
        .text
        .lines()
        .skip(info.top)
        .take(info.height)
        .map(Line::raw)
        .collect();
    frame.render_widget(
        Paragraph::new(lines).scroll((0, info.left.min(u16::MAX as usize) as u16)),
        body,
    );
}

fn border(active: bool) -> Style {
    Style::default().fg(if active {
        Color::LightCyan
    } else {
        Color::DarkGray
    })
}

fn draw_scrollbar(frame: &mut Frame<'_>, area: Rect, rows: usize, top: usize) -> Rect {
    let height = area.height as usize;
    if area.width < 2 || height < 2 || rows <= height {
        return area;
    }
    let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_symbol(Some("┊"))
        .thumb_symbol("▐")
        .track_style(Style::default().fg(Color::DarkGray))
        .thumb_style(Style::default().fg(Color::LightCyan));
    // 可滚动位置数包含首尾两个偏移。控件会用它和视口高度计算滑块比例。
    let mut state = ScrollbarState::new(rows - height + 1)
        .viewport_content_length(height)
        .position(top);
    frame.render_stateful_widget(bar, area, &mut state);
    Rect::new(area.x, area.y, area.width - 1, area.height)
}

fn log_span(text: &str, style: Style) -> Span<'_> {
    if text.contains('\t') {
        Span::styled(text.replace('\t', "    "), style)
    } else {
        Span::styled(text, style)
    }
}

fn fit_width(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut remaining = width - 1;
    let mut fitted: String = text
        .chars()
        .take_while(|ch| {
            let cells = ch.width().unwrap_or(0);
            if cells > remaining {
                return false;
            }
            remaining -= cells;
            true
        })
        .collect();
    fitted.push('…');
    fitted
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ratatui::{Terminal, backend::TestBackend};

    use crate::config::Config;

    use super::*;

    fn test_workspace(labels: &[&str]) -> Workspace {
        let tasks: Vec<_> = labels
            .iter()
            .map(|label| serde_json::json!({ "label": label, "type": "shell", "command": "true" }))
            .collect();
        let config: Config = serde_json::from_value(serde_json::json!({
            "version": "2.0.0",
            "tasks": tasks,
        }))
        .unwrap();
        Workspace {
            root: PathBuf::from("/tmp/vscode-task-test"),
            file: PathBuf::from("/tmp/vscode-task-test/.vscode/tasks.json"),
            config,
        }
    }

    #[test]
    fn task_filter_matches_across_words_in_order() {
        let matcher = SkimMatcherV2::default().respect_case();
        let name = "start local server";
        assert!(task_score(&matcher, name, &["locser"]).is_some());
        assert!(task_score(&matcher, name, &["ser", "loc"]).is_some());
        assert!(task_score(&matcher, name, &["serloc"]).is_none());
        assert!(task_score(&matcher, name, &["local", "debug"]).is_none());
    }

    #[test]
    fn double_click_requires_same_task_within_window_and_resets_after_trigger() {
        let workspace = test_workspace(&["build", "test"]);
        let mut app = App::new(&workspace).unwrap();
        let start = Instant::now();

        assert!(!app.register_task_click(0, start));
        assert!(app.register_task_click(0, start + Duration::from_millis(200)));
        // 三击不会再次触发双击。
        assert!(!app.register_task_click(0, start + Duration::from_millis(300)));

        // 超出时间窗口不算双击。
        let later = start + DOUBLE_CLICK_WINDOW + Duration::from_millis(400);
        assert!(!app.register_task_click(0, later));

        // 切换到不同任务不算双击。
        assert!(!app.register_task_click(1, later + Duration::from_millis(100)));
        assert!(app.register_task_click(1, later + Duration::from_millis(200)));
    }

    #[test]
    fn task_at_respects_scroll_offset_and_bounds() {
        let workspace = test_workspace(&["a", "b", "c"]);
        let mut app = App::new(&workspace).unwrap();
        app.screen.tasks = Rect::new(1, 2, 20, 2);
        app.task_top = 1;

        assert_eq!(app.task_at(1), None);
        assert_eq!(app.task_at(2), Some(1));
        assert_eq!(app.task_at(3), Some(2));
        assert_eq!(app.task_at(4), None);
    }

    #[test]
    fn hover_highlights_task_rows_title_and_controls() {
        let workspace = test_workspace(&["build", "test"]);
        let mut app = App::new(&workspace).unwrap();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        // 先渲染一帧获取各交互区域。
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let second_task_pos = Position::new(app.screen.tasks.x + 1, app.screen.tasks.y + 1);
        let first_control = app.screen.controls[0].0;
        let title_pos = Position::new(app.screen.task_title.x + 2, app.screen.task_title.y);

        // 悬停未选中的任务行。
        app.hover = Some(second_task_pos);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let cell = &terminal.backend().buffer()[second_task_pos];
        assert_eq!(cell.bg, Color::Rgb(46, 56, 58));

        // 悬停底部操作按钮。
        app.hover = Some(Position::new(first_control.x, first_control.y));
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let button_cell = &terminal.backend().buffer()[(first_control.x, first_control.y)];
        assert_eq!(button_cell.bg, Color::Rgb(41, 66, 62));

        // 悬停任务筛选标题。
        app.hover = Some(title_pos);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let title_cell = &terminal.backend().buffer()[title_pos];
        assert_eq!(title_cell.bg, Color::Rgb(41, 66, 62));

        // 打开详情弹窗时屏蔽背景 hover 高亮。
        app.hover = Some(second_task_pos);
        app.info = Some(TaskInfo::default());
        assert!(!app.is_hovered(Rect::new(second_task_pos.x, second_task_pos.y, 1, 1)));
    }
}
