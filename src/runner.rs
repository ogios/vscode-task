use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env,
    fmt::Write,
    os::unix::process::ExitStatusExt,
    path::{self, PathBuf},
    process::{Command, ExitStatus},
    sync::OnceLock,
    thread,
};

use anyhow::{Context, Result, bail, ensure};

use crate::config::{Argument, CommandSettings, DependencyOrder, Quoting, Workspace};

pub struct RunPlan<'a> {
    tasks: HashMap<&'a str, PlannedTask<'a>>,
    entry: &'a str,
}

struct PlannedTask<'a> {
    kind: &'a str,
    detail: Option<&'a str>,
    is_background: bool,
    command: Option<Command>,
    dependencies: Vec<&'a str>,
    order: DependencyOrder,
    result: OnceLock<RunResult>,
}

#[derive(Clone)]
pub struct TaskFailure {
    pub code: i32,
    pub message: String,
}

type RunResult = std::result::Result<(), TaskFailure>;

impl<'a> RunPlan<'a> {
    /// 在启动命令前解析任务图，检查循环引用和不支持的配置。
    pub fn new(workspace: &'a Workspace, label: &'a str) -> Result<Self> {
        let mut tasks = HashMap::new();
        let cwd = env::current_dir()?;
        plan_task(workspace, label, &cwd, &mut HashSet::new(), &mut tasks)?;
        Ok(Self {
            tasks,
            entry: label,
        })
    }

    pub fn print(&self) {
        let mut text = String::new();
        self.write_dependency_order(self.entry, &mut HashSet::new(), &mut text, false);
        print!("{text}");
    }

    /// 显示当前任务及其依赖的实际启动参数。
    pub fn details(&self) -> String {
        let mut text = String::new();
        self.write_task(self.entry, &mut text, true);
        let mut shown = HashSet::new();
        for dependency in &self.tasks[self.entry].dependencies {
            self.write_dependency_order(dependency, &mut shown, &mut text, true);
        }
        text
    }

    fn write_dependency_order(
        &self,
        label: &'a str,
        shown: &mut HashSet<&'a str>,
        text: &mut String,
        detailed: bool,
    ) {
        if !shown.insert(label) {
            return;
        }
        for dependency in &self.tasks[label].dependencies {
            self.write_dependency_order(dependency, shown, text, detailed);
        }
        if detailed {
            text.push('\n');
        }
        self.write_task(label, text, detailed);
    }

    fn write_task(&self, label: &str, text: &mut String, detailed: bool) {
        let task = &self.tasks[label];
        writeln!(text, "{label}:").unwrap();
        if detailed {
            if let Some(detail) = task.detail {
                writeln!(text, "  {detail}").unwrap();
            }
            let kind = if task.command.is_some() {
                task.kind
            } else {
                "compound"
            };
            writeln!(text, "  type: {kind}").unwrap();
            if task.is_background {
                writeln!(text, "  isBackground: true").unwrap();
            }
        }
        let order = match task.order {
            DependencyOrder::Parallel => "parallel",
            DependencyOrder::Sequence => "sequence",
        };
        if !task.dependencies.is_empty() {
            writeln!(text, "  dependsOn ({order}): {:?}", task.dependencies).unwrap();
        }
        if let Some(command) = &task.command {
            writeln!(
                text,
                "  cwd: {}",
                command.get_current_dir().unwrap().display()
            )
            .unwrap();
            writeln!(
                text,
                "  command: {:?} {:?}",
                command.get_program(),
                command.get_args().collect::<Vec<_>>()
            )
            .unwrap();
            if detailed {
                for (key, value) in command.get_envs() {
                    if let Some(value) = value {
                        writeln!(text, "  env: {}={value:?}", key.to_string_lossy()).unwrap();
                    }
                }
            }
        }
    }

    pub fn run(&self) -> RunResult {
        self.run_task(self.entry)
    }

    fn run_task(&self, label: &'a str) -> RunResult {
        let task = &self.tasks[label];
        // 多条依赖分支可能引用同一任务。共享执行结果，保证每次运行只执行一次。
        task.result
            .get_or_init(|| {
                if matches!(task.order, DependencyOrder::Parallel) && task.dependencies.len() > 1 {
                    thread::scope(|scope| {
                        let workers: Vec<_> = task
                            .dependencies
                            .iter()
                            .map(|&dependency| scope.spawn(move || self.run_task(dependency)))
                            .collect();
                        for worker in workers {
                            worker.join().expect("dependency worker panicked")?;
                        }
                        Ok(())
                    })?;
                } else {
                    for dependency in &task.dependencies {
                        self.run_task(dependency)?;
                    }
                }

                if let Some(planned) = &task.command {
                    let status = Command::new(planned.get_program())
                        .args(planned.get_args())
                        .current_dir(planned.get_current_dir().unwrap())
                        .envs(
                            planned
                                .get_envs()
                                .filter_map(|(key, value)| Some((key, value?))),
                        )
                        .status()
                        .map_err(|error| TaskFailure {
                            code: 1,
                            message: format!("Could not start {label:?}: {error}"),
                        })?;
                    if !status.success() {
                        return Err(TaskFailure {
                            code: exit_code(status),
                            message: format!("Task {label:?} ended with {status}"),
                        });
                    }
                }
                Ok(())
            })
            .clone()
    }
}

pub fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

fn plan_task<'a>(
    workspace: &'a Workspace,
    label: &'a str,
    cwd: &path::Path,
    visiting: &mut HashSet<&'a str>,
    tasks: &mut HashMap<&'a str, PlannedTask<'a>>,
) -> Result<()> {
    if tasks.contains_key(label) {
        return Ok(());
    }
    let is_dependency = !visiting.is_empty();
    ensure!(
        visiting.insert(label),
        "Circular task dependency at {label:?}"
    );
    let task = workspace.config.task(label)?;
    ensure!(
        !is_dependency || !task.is_background,
        "Background dependency {label:?} requires a VS Code problem matcher"
    );
    let dependencies = task
        .dependencies()
        .with_context(|| format!("Task {label:?}"))?;

    let defaults = &workspace.config.settings;
    let task_settings = &task.settings;
    let settings = [
        Some(&defaults.shared),
        defaults.platform.as_ref(),
        Some(&task_settings.shared),
        task_settings.platform.as_ref(),
    ];
    let mut highest_priority = settings.iter().rev().flatten();
    let task_command = settings[2..]
        .iter()
        .rev()
        .flatten()
        .find_map(|settings| settings.command.as_ref());
    let command = match task_command {
        Some(command) => Some(command),
        None if dependencies.is_empty() => highest_priority
            .clone()
            .find_map(|settings| settings.command.as_ref()),
        None => None,
    };
    let kind = highest_priority
        .find_map(|settings| settings.kind.as_deref())
        .unwrap_or("process");
    ensure!(
        matches!(kind, "shell" | "process"),
        "Task {label:?} uses unsupported type {kind:?}"
    );
    ensure!(
        command.is_some() || !dependencies.is_empty(),
        "Task {label:?} has no command or dependencies"
    );
    let command = command
        .map(|command| {
            build_command(
                workspace,
                cwd,
                kind,
                command,
                task_command.is_some(),
                &settings,
            )
        })
        .transpose()
        .with_context(|| format!("Task {label:?}"))?;

    for dependency in &dependencies {
        plan_task(workspace, dependency, cwd, visiting, tasks)
            .with_context(|| format!("Dependency of {label:?}"))?;
    }
    visiting.remove(label);
    tasks.insert(
        label,
        PlannedTask {
            kind,
            detail: task.detail.as_deref(),
            is_background: task.is_background,
            command,
            dependencies,
            order: task.depends_order,
            result: OnceLock::new(),
        },
    );
    Ok(())
}

fn build_command(
    workspace: &Workspace,
    cwd: &path::Path,
    kind: &str,
    command: &Argument,
    has_task_command: bool,
    settings: &[Option<&CommandSettings>; 4],
) -> Result<Command> {
    let resolve = |value: &str| resolve_variables(value, workspace, cwd);
    let raw_program = command.value();
    let program = resolve(raw_program)?;
    ensure!(!program.trim().is_empty(), "Empty command");

    let options: Vec<_> = settings
        .iter()
        .flatten()
        .filter_map(|settings| settings.options.as_ref())
        .collect();
    let task_dir = options
        .iter()
        .rev()
        .find_map(|options| options.cwd.as_deref())
        .map(resolve)
        .transpose()?
        .map_or_else(|| workspace.root.clone(), |path| workspace.root.join(path));
    let mut task_env = BTreeMap::new();
    for options in &options {
        task_env.extend(&options.env);
    }
    let task_env = task_env
        .into_iter()
        .map(|(key, value)| Ok((key, resolve(value)?)))
        .collect::<Result<Vec<_>>>()?;

    let task_args = command_args(&settings[2..]);
    let args = if has_task_command {
        &[]
    } else {
        command_args(&settings[..2])
    };
    let args = args
        .iter()
        .chain(task_args)
        .map(|arg| Ok((arg, resolve(arg.value())?)))
        .collect::<Result<Vec<_>>>()?;

    let mut invocation = if kind == "process" {
        // 相对路径包含目录时，以任务 cwd 为基准，避免依赖 Command 的平台差异。
        let executable = PathBuf::from(program);
        let executable = if executable.is_relative()
            && executable.as_os_str().as_encoded_bytes().contains(&b'/')
        {
            task_dir.join(executable)
        } else {
            executable
        };
        let mut invocation = Command::new(executable);
        invocation.args(args.into_iter().map(|(_, value)| value));
        invocation
    } else {
        let shell = options
            .iter()
            .rev()
            .find_map(|options| options.shell.as_ref());
        let executable = shell
            .and_then(|shell| shell.executable.as_deref())
            .map(resolve)
            .transpose()?
            .unwrap_or_else(|| "/bin/sh".into());
        let shell_args = shell
            .and_then(|shell| shell.args.as_deref())
            .map(|args| {
                args.iter()
                    .map(|arg| resolve(arg))
                    .collect::<Result<Vec<_>>>()
            })
            .transpose()?
            .unwrap_or_else(|| vec!["-c".into()]);
        // 单个字符串可包含管道或重定向，按 shell 命令行执行。
        let line = if args.is_empty()
            && matches!(command, Argument::Plain(_))
            && (program == raw_program || needs_quotes(raw_program))
        {
            program
        } else {
            let words = std::iter::once((command, program)).chain(args);
            words
                .map(|(argument, value)| quote(argument, value))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mut invocation = Command::new(executable);
        invocation.args(shell_args).arg(line);
        invocation
    };
    invocation.current_dir(task_dir).envs(task_env);
    Ok(invocation)
}

fn command_args<'a>(settings: &[Option<&'a CommandSettings>]) -> &'a [Argument] {
    settings
        .iter()
        .rev()
        .flatten()
        .find_map(|settings| settings.args.as_deref())
        .unwrap_or_default()
}

fn needs_quotes(value: &str) -> bool {
    let mut chars = value.chars();
    let mut quoted_by = None;
    while let Some(ch) = chars.next() {
        match quoted_by {
            Some(quote) if ch == quote => quoted_by = None,
            Some('"') if ch == '\\' => {
                chars.next();
            }
            Some(_) => (),
            None if ch == '\\' => {
                chars.next();
            }
            None if matches!(ch, '\'' | '"') => quoted_by = Some(ch),
            None if ch.is_whitespace() => return true,
            None => (),
        }
    }
    false
}

fn quote(argument: &Argument, value: String) -> String {
    match argument {
        Argument::Plain(_) if value.is_empty() || needs_quotes(&value) => {
            format!("'{}'", value.replace('\'', "'\\''"))
        }
        Argument::Plain(_) => value,
        Argument::Quoted {
            quoting: Quoting::Strong,
            ..
        } => {
            format!("'{}'", value.replace('\'', "'\\''"))
        }
        Argument::Quoted {
            quoting: Quoting::Weak,
            ..
        } => {
            format!("\"{}\"", value.replace('"', "\\\""))
        }
        Argument::Quoted {
            quoting: Quoting::Escape,
            ..
        } if value.is_empty() => "''".into(),
        Argument::Quoted {
            quoting: Quoting::Escape,
            ..
        } => {
            let mut escaped = String::new();
            for ch in value.chars() {
                if ch == '\n' {
                    escaped.push_str("'\n'");
                    continue;
                }
                if ch.is_whitespace() || "\\`$\"'|&;<>*?[]{}()!#~".contains(ch) {
                    escaped.push('\\');
                }
                escaped.push(ch);
            }
            escaped
        }
    }
}

fn resolve_variables(value: &str, workspace: &Workspace, cwd: &path::Path) -> Result<String> {
    let mut output = String::new();
    let mut rest = value;
    while let Some((prefix, tail)) = rest.split_once("${") {
        let Some((name, suffix)) = tail.split_once('}') else {
            break;
        };
        output.push_str(prefix);
        match name {
            "workspaceFolder" | "workspaceRoot" => {
                output.push_str(&workspace.root.to_string_lossy())
            }
            "workspaceFolderBasename" => {
                if let Some(name) = workspace.root.file_name() {
                    output.push_str(&name.to_string_lossy());
                }
            }
            "cwd" => output.push_str(&cwd.to_string_lossy()),
            "userHome" => output.push_str(
                &env::home_dir()
                    .context("Home directory is unavailable")?
                    .to_string_lossy(),
            ),
            "pathSeparator" | "/" => output.push(path::MAIN_SEPARATOR),
            _ if name.starts_with("env:") => {
                if let Some(value) = env::var_os(&name[4..]) {
                    output.push_str(&value.to_string_lossy());
                }
            }
            name if name.contains(':')
                || matches!(
                    name,
                    "file"
                        | "fileWorkspaceFolder"
                        | "fileBasename"
                        | "fileBasenameNoExtension"
                        | "relativeFile"
                        | "relativeFileDirname"
                        | "fileExtname"
                        | "fileDirname"
                        | "fileDirnameBasename"
                        | "lineNumber"
                        | "columnNumber"
                        | "selectedText"
                        | "execPath"
                        | "defaultBuildTask"
                ) =>
            {
                bail!("Unsupported VS Code variable ${{{name}}}")
            }
            name => {
                output.push_str("${");
                output.push_str(name);
                output.push('}');
            }
        }
        rest = suffix;
    }
    output.push_str(rest);
    Ok(output)
}
