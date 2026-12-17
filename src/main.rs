mod config;
mod jobs;
mod logs;
mod pins;
mod runner;
mod tui;

use std::{path::PathBuf, process::ExitCode};

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::{config::Workspace, runner::RunPlan};

#[derive(Parser)]
#[command(version, about = "在终端运行 VS Code 任务")]
struct Cli {
    /// 工作区目录。默认向上查找最近的 .vscode/tasks.json。
    #[arg(short = 'C', long, global = true)]
    workspace: Option<PathBuf>,

    /// 配置文件路径。相对路径从工作区目录解析。
    #[arg(short, long, global = true)]
    file: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// 列出任务标签。
    List,
    /// 在当前终端直接运行任务。
    Run {
        /// 任务标签。
        label: String,
        /// 显示依赖和命令。
        #[arg(long)]
        dry_run: bool,
    },
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("vscode-task: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let workspace = Workspace::load(cli.workspace, cli.file)?;
    match cli.command {
        None => tui::run(&workspace)?,
        Some(Action::List) => {
            for label in workspace
                .config
                .tasks
                .iter()
                .filter_map(|task| task.label.as_deref())
            {
                println!("{label}");
            }
        }
        Some(Action::Run { label, dry_run }) => {
            let plan = RunPlan::new(&workspace, &label)?;
            if dry_run {
                plan.print();
            } else if let Err(failure) = plan.run() {
                eprintln!("vscode-task: {}", failure.message);
                return Ok(ExitCode::from(u8::try_from(failure.code).unwrap_or(1)));
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}
