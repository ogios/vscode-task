# vscode-task

在 Linux 终端中执行 VS Code 任务。需要 Rust 1.88 或更新版本。

```sh
cargo run -- -C ./example-project
cargo run -- -C ./example-project list
cargo run -- -C ./example-project run --dry-run 'Build project'
```

默认向上查找最近的 `.vscode/tasks.json`。可用 `-C` 指定工作区，用 `--file` 指定配置文件。将示例中的 `./example-project` 和 `Build project` 替换为自己的工作区路径和任务名称。

## 操作

| 操作 | 按键 |
| --- | --- |
| 切换任务栏和日志栏 | `h/l` 或 `Tab` |
| 移动和翻半页 | `j/k`、`Ctrl-D/U` |
| 运行、停止、置顶 | 任务栏 `Enter`、`x`、`p` |
| 实时筛选任务名 | `f` 输入，`Enter` 应用，`Esc` 撤销编辑。退出编辑后按 `Esc` 清除筛选 |
| 查看任务详情 | `i` 打开，`Esc` 返回。用 `j/k` 或鼠标滚轮滚动 |
| 搜索日志 | `/` 输入，`Enter` 确认，`Esc` 恢复位置，`n/N` 循环跳转 |
| 到日志顶部或底部 | `gg` 到顶部，`G` 到底部并跟随新输出 |
| 高亮并复制整行 | `v` 开始选行，用移动键扩展，`y` 复制，`Esc` 取消 |
| 退出 | `q` 退出，`Q` 停止所有运行中的任务并退出 |

支持鼠标悬停高亮、单击选中任务、双击启动任务、右键停止任务、点击底部操作、滚轮移动和拖选日志行。复制使用 Wayland 或 X11 剪贴板，也可由终端通过 OSC 52 接收。

任务筛选使用内置的 Skim 匹配器。输入 `locser` 可找到 `Start local server`，空格可分隔多个搜索词。

任务列表或日志超过一屏时，右侧滚动条显示当前可见范围。
长日志随窗口宽度折行。选区按日志行处理，复制时保留原有换行。
日志保留 ANSI 颜色，搜索和复制使用日志文本。

按 `x` 向任务进程组发送 `SIGINT`，并跟随关闭期间的日志。停止中显示方块，退出后恢复圆点。停止过程中再次按 `x` 会强制终止。

置顶项显示在任务列表顶部。状态按工作区保存至 `$XDG_DATA_HOME/vscode-task/pins`，默认数据目录是 `~/.local/share`。

## 执行范围

支持 JSONC、`shell`、`process`、`dependsOn`、`dependsOrder`、`cwd`、环境变量、Linux 覆盖和工作区变量。Shell 默认使用 `/bin/sh -c`，可用 `options.shell` 指定。

TUI 任务并行执行，各自保存最近 5,000 行或 2 MiB 的日志。需要交互式输入时，用 `run` 直接在终端运行。

扩展提供的任务、编辑器输入变量和依赖问题匹配器判定就绪的后台任务需要在 VS Code 中运行。日志搜索逐行匹配，支持常用 Vim 正则写法。
