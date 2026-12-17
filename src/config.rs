use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    path::PathBuf,
};

use anyhow::{Context, Result, bail, ensure};
use jsonc_parser::{ParseOptions, parse_to_serde_value};
use serde::Deserialize;
use serde_json::Value;

const DEFAULT_CONFIG: &str = ".vscode/tasks.json";

pub struct Workspace {
    pub root: PathBuf,
    pub file: PathBuf,
    pub config: Config,
}

impl Workspace {
    /// 从指定目录加载任务，或向上查找最近的工作区。
    pub fn load(root: Option<PathBuf>, file: Option<PathBuf>) -> Result<Self> {
        let root = match (root, &file) {
            (Some(root), _) => root,
            (None, Some(_)) => env::current_dir()?,
            (None, None) => {
                let cwd = env::current_dir()?;
                let mut root = None;
                for dir in cwd.ancestors() {
                    if dir.join(DEFAULT_CONFIG).try_exists()? {
                        root = Some(dir.to_path_buf());
                        break;
                    }
                }
                root.with_context(|| format!("No {DEFAULT_CONFIG} found above {}", cwd.display()))?
            }
        };
        let root = root
            .canonicalize()
            .with_context(|| format!("Invalid workspace {}", root.display()))?;
        ensure!(
            root.is_dir(),
            "Workspace is not a directory: {}",
            root.display()
        );
        let file = root.join(file.unwrap_or_else(|| DEFAULT_CONFIG.into()));
        let contents = fs::read_to_string(&file)
            .with_context(|| format!("Could not read {}", file.display()))?;
        let config = Config::parse(&contents)
            .with_context(|| format!("Could not load {}", file.display()))?;
        Ok(Self { root, file, config })
    }
}

#[derive(Deserialize)]
pub struct Config {
    version: Option<String>,
    #[serde(default)]
    pub tasks: Vec<Task>,
    #[serde(flatten)]
    pub settings: PlatformSettings,
}

impl Config {
    fn parse(contents: &str) -> Result<Self> {
        let options = ParseOptions {
            allow_comments: true,
            allow_trailing_commas: true,
            allow_loose_object_property_names: false,
            allow_missing_commas: false,
            allow_single_quoted_strings: false,
            allow_hexadecimal_numbers: false,
            allow_unary_plus_numbers: false,
            allow_bare_decimal_point_numbers: false,
            allow_non_finite_numbers: false,
            allow_extended_string_escapes: false,
        };
        let config: Self = parse_to_serde_value(contents.trim_start_matches('\u{feff}'), &options)?;
        if let Some(version) = &config.version {
            ensure!(
                version == "2.0.0",
                "Unsupported tasks.json version: {version}"
            );
        }
        let mut labels = HashSet::new();
        for label in config.tasks.iter().filter_map(|task| task.label.as_deref()) {
            ensure!(labels.insert(label), "Duplicate task label: {label:?}");
        }
        Ok(config)
    }

    pub fn task(&self, label: &str) -> Result<&Task> {
        self.tasks
            .iter()
            .find(|task| task.label.as_deref() == Some(label))
            .with_context(|| format!("Task {label:?} was not found"))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub label: Option<String>,
    pub detail: Option<String>,
    depends_on: Option<Value>,
    #[serde(default)]
    pub depends_order: DependencyOrder,
    #[serde(default)]
    pub is_background: bool,
    #[serde(flatten)]
    pub settings: PlatformSettings,
}

impl Task {
    /// 复合任务通过同一工作区内的标签引用依赖。
    pub fn dependencies(&self) -> Result<Vec<&str>> {
        match &self.depends_on {
            None => Ok(Vec::new()),
            Some(Value::String(label)) => Ok(vec![label]),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| item.as_str().context("dependsOn expects task labels"))
                .collect(),
            Some(_) => bail!("dependsOn expects a task label or an array of labels"),
        }
    }
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DependencyOrder {
    #[default]
    Parallel,
    Sequence,
}

#[derive(Deserialize)]
pub struct PlatformSettings {
    #[serde(flatten)]
    pub shared: CommandSettings,
    #[cfg_attr(target_os = "macos", serde(rename = "osx"))]
    #[cfg_attr(not(target_os = "macos"), serde(rename = "linux"))]
    pub platform: Option<CommandSettings>,
}

#[derive(Default, Deserialize)]
pub struct CommandSettings {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub command: Option<Argument>,
    pub args: Option<Vec<Argument>>,
    pub options: Option<Options>,
}

#[derive(Deserialize)]
pub struct Options {
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub shell: Option<Shell>,
}

#[derive(Deserialize)]
pub struct Shell {
    pub executable: Option<String>,
    pub args: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum Argument {
    Plain(String),
    Quoted { value: String, quoting: Quoting },
}

impl Argument {
    pub fn value(&self) -> &str {
        match self {
            Self::Plain(value) | Self::Quoted { value, .. } => value,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Quoting {
    Strong,
    Weak,
    Escape,
}
