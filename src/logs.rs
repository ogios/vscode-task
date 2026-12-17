use std::{
    collections::VecDeque,
    mem::size_of,
    ops::{Range, RangeInclusive},
};

use anyhow::{Result, bail};
use ratatui::style::Style;
use regex::{Regex, RegexBuilder};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const MAX_ROWS: usize = 5_000;
const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_ROW_BYTES: usize = 8 * 1024;

#[derive(Default)]
pub struct Log {
    rows: VecDeque<LogLine>,
    first: usize,
    bytes: usize,
    ended: bool,
    overwrite_at: Option<usize>,
}

impl Log {
    /// 返回首个受影响的行号。保留最近的输出，行号在裁剪后继续递增。
    pub fn append(&mut self, text: &str, style: Style) -> usize {
        let changed = self.first + self.rows.len().saturating_sub(usize::from(!self.ended));
        for ch in text.chars() {
            if ch == '\r' {
                self.overwrite_at = Some(0);
                continue;
            }
            if self.ended || self.rows.is_empty() {
                self.rows.push_back(LogLine::default());
                self.ended = false;
            }
            if ch == '\n' {
                self.ended = true;
                self.overwrite_at = None;
                continue;
            }
            let line = self.rows.back_mut().unwrap();
            if let Some(offset) = self.overwrite_at.filter(|&offset| offset < line.text.len()) {
                let previous_bytes = line.bytes();
                self.overwrite_at = Some(line.overwrite(offset, ch, style));
                self.bytes = self.bytes - previous_bytes + line.bytes();
                continue;
            }
            self.overwrite_at = None;
            if line.text.len() + ch.len_utf8() > MAX_ROW_BYTES {
                self.rows.push_back(LogLine::default());
            }
            let line = self.rows.back_mut().unwrap();
            if line
                .styles
                .last()
                .map_or_else(Style::default, |record| record.style)
                != style
            {
                line.styles.push(LogStyle {
                    offset: line.text.len(),
                    style,
                });
                self.bytes += size_of::<LogStyle>();
            }
            line.text.push(ch);
            self.bytes += ch.len_utf8();
        }

        while self.rows.len() > MAX_ROWS || self.bytes > MAX_BYTES {
            let line = self.rows.pop_front().unwrap();
            self.bytes -= line.bytes();
            self.first += 1;
        }
        changed
    }

    pub fn first(&self) -> usize {
        self.first
    }

    pub fn end(&self) -> usize {
        self.first + self.rows.len()
    }

    pub fn row(&self, number: usize) -> Option<&str> {
        self.line(number).map(|line| line.text.as_str())
    }

    pub fn line(&self, number: usize) -> Option<&LogLine> {
        self.rows.get(number.checked_sub(self.first)?)
    }

    pub fn copy(&self, rows: RangeInclusive<usize>) -> String {
        rows.filter_map(|row| self.row(row))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Default)]
pub struct LogLine {
    text: String,
    styles: Vec<LogStyle>,
}

struct LogStyle {
    offset: usize,
    style: Style,
}

impl LogLine {
    fn bytes(&self) -> usize {
        self.text.len() + self.styles.len() * size_of::<LogStyle>()
    }

    fn overwrite(&mut self, start: usize, ch: char, style: Style) -> usize {
        let mut utf8 = [0; 4];
        let written: &str = ch.encode_utf8(&mut utf8);
        let width = display_width(written);
        let mut end = start;
        let mut covered = 0;
        for cluster in self.text[start..].graphemes(true) {
            if covered >= width {
                break;
            }
            end += cluster.len();
            covered += display_width(cluster);
        }

        // 覆盖宽字符的一部分时，其余显示列用空格补齐。
        let padding = covered.saturating_sub(width);
        let replacement_end = start + written.len() + padding;
        let first_style = self.styles.partition_point(|record| record.offset < start);
        let first_kept_style = self.styles.partition_point(|record| record.offset <= end);
        let before = self.style_before(first_style);
        let after = self.style_before(first_kept_style);
        let changes = [
            (before != style).then_some(LogStyle {
                offset: start,
                style,
            }),
            (end < self.text.len() && style != after).then_some(LogStyle {
                offset: replacement_end,
                style: after,
            }),
        ];
        for record in &mut self.styles[first_kept_style..] {
            record.offset = record.offset - end + replacement_end;
        }
        self.styles
            .splice(first_style..first_kept_style, changes.into_iter().flatten());
        if padding == 0 {
            self.text.replace_range(start..end, written);
        } else {
            let mut replacement = String::from(written);
            replacement.extend(std::iter::repeat_n(' ', padding));
            self.text.replace_range(start..end, &replacement);
        }

        if self.text.len() > MAX_ROW_BYTES {
            let mut limit = MAX_ROW_BYTES;
            while !self.text.is_char_boundary(limit) {
                limit -= 1;
            }
            self.text.truncate(limit);
            self.styles
                .truncate(self.styles.partition_point(|record| record.offset < limit));
        }
        (start + written.len()).min(self.text.len())
    }

    fn style_before(&self, index: usize) -> Style {
        index
            .checked_sub(1)
            .map_or_else(Style::default, |last| self.styles[last].style)
    }

    /// 取原始日志的一段文字及其颜色。字节边界来自折行或搜索结果。
    pub fn styled(&self, range: Range<usize>) -> impl Iterator<Item = (&str, Style)> {
        let mut index = self
            .styles
            .partition_point(|record| record.offset <= range.start);
        let mut style = self.style_before(index);
        let mut offset = range.start;
        std::iter::from_fn(move || {
            if offset >= range.end {
                return None;
            }
            let next = self
                .styles
                .get(index)
                .filter(|record| record.offset < range.end);
            let end = next.map_or(range.end, |record| record.offset);
            let span = (&self.text[offset..end], style);
            if let Some(record) = next {
                style = record.style;
                index += 1;
            }
            offset = end;
            Some(span)
        })
    }
}

fn display_width(cluster: &str) -> usize {
    if cluster == "\t" { 4 } else { cluster.width() }
}

#[derive(Clone, Copy)]
pub struct LogView {
    pub row: usize,
    pub column: usize,
    pub top: (usize, usize),
    pub anchor: Option<usize>,
    pub follow: bool,
}

impl Default for LogView {
    fn default() -> Self {
        Self {
            row: 0,
            column: 0,
            top: (0, 0),
            anchor: None,
            follow: true,
        }
    }
}

impl LogView {
    pub fn adjust(&mut self, layout: &LogLayout, height: usize) {
        let Some(last) = layout.len().checked_sub(1) else {
            return;
        };
        let first_row = layout.line(0).unwrap().row;
        let last_row = layout.line(last).unwrap().row;
        let height = height.max(1);
        let cursor = if self.follow {
            last
        } else {
            layout.index((self.row, self.column))
        };
        let line = layout.line(cursor).unwrap();
        if self.follow || line.row != self.row {
            (self.row, self.column) = line.position();
        }
        let limit = layout.len().saturating_sub(height);
        let top = if self.follow {
            limit
        } else {
            layout
                .index(self.top)
                .clamp((cursor + 1).saturating_sub(height), cursor)
                .min(limit)
        };
        self.top = layout.line(top).unwrap().position();
        self.anchor = self.anchor.map(|anchor| anchor.clamp(first_row, last_row));
    }

    pub fn selection(self) -> RangeInclusive<usize> {
        let anchor = self.anchor.unwrap_or(self.row);
        anchor.min(self.row)..=anchor.max(self.row)
    }
}

#[derive(Clone, Copy)]
pub struct DisplayLine {
    pub row: usize,
    pub start: usize,
    pub end: usize,
}

impl DisplayLine {
    pub fn position(self) -> (usize, usize) {
        (self.row, self.start)
    }
}

#[derive(Default)]
pub struct LogLayout {
    width: usize,
    lines: VecDeque<DisplayLine>,
}

impl LogLayout {
    /// 调整宽度时重新折行。显示行保留原始日志行号和字节范围，供选区和搜索使用。
    pub fn reflow(&mut self, log: &Log, width: usize) {
        let width = width.max(1);
        if self.width != width {
            self.width = width;
            self.lines.clear();
            self.refresh(log, log.first());
        }
    }

    /// 重新折行受新输出影响的尾部。
    pub fn refresh(&mut self, log: &Log, changed: usize) {
        if self.width == 0 {
            return;
        }
        let changed = changed.max(log.first());
        let retained = self.lines.partition_point(|line| line.row < changed);
        self.lines.truncate(retained);
        let removed = self.lines.partition_point(|line| line.row < log.first());
        self.lines.drain(..removed);
        for row in changed..log.end() {
            let text = log.row(row).unwrap();
            let mut start = 0;
            let mut columns = 0;
            for (offset, cluster) in text.grapheme_indices(true) {
                let width = display_width(cluster);
                if offset > start && columns + width > self.width {
                    self.lines.push_back(DisplayLine {
                        row,
                        start,
                        end: offset,
                    });
                    start = offset;
                    columns = 0;
                }
                columns += width;
            }
            self.lines.push_back(DisplayLine {
                row,
                start,
                end: text.len(),
            });
        }
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn line(&self, index: usize) -> Option<DisplayLine> {
        self.lines.get(index).copied()
    }

    pub fn index(&self, position: (usize, usize)) -> usize {
        self.lines
            .partition_point(|line| line.position() <= position)
            .saturating_sub(1)
    }
}

#[derive(Clone, Copy)]
pub struct Hit {
    pub row: usize,
    pub start: usize,
    pub end: usize,
}

pub struct Search {
    pub query: String,
    regex: Regex,
    hits: Vec<Hit>,
}

impl Search {
    pub fn new(query: String, log: &Log) -> Result<Self> {
        let regex = compile(&query)?;
        let mut search = Self {
            query,
            regex,
            hits: Vec::new(),
        };
        search.refresh(log, log.first());
        Ok(search)
    }

    /// 只重查新增或继续写入的行，并删除已裁剪的匹配。
    pub fn refresh(&mut self, log: &Log, changed: usize) {
        let changed = changed.max(log.first());
        let removed = self.hits.partition_point(|hit| hit.row < log.first());
        let retained = self.hits.partition_point(|hit| hit.row < changed);
        self.hits.truncate(retained);
        self.hits.drain(..removed);
        for row in changed..log.end() {
            self.hits
                .extend(self.regex.find_iter(log.row(row).unwrap()).map(|hit| Hit {
                    row,
                    start: hit.start(),
                    end: hit.end(),
                }));
        }
    }

    pub fn on_row(&self, row: usize) -> &[Hit] {
        let start = self.hits.partition_point(|hit| hit.row < row);
        let end = self.hits.partition_point(|hit| hit.row <= row);
        &self.hits[start..end]
    }

    pub fn location(&self, view: LogView) -> (usize, usize) {
        let position = (view.row, view.column);
        let current = self
            .hits
            .binary_search_by_key(&position, |hit| (hit.row, hit.start));
        (current.map_or(0, |index| index + 1), self.hits.len())
    }

    pub fn next(&self, view: LogView, forward: bool) -> Option<Hit> {
        let position = (view.row, view.column);
        if forward {
            let index = self
                .hits
                .partition_point(|hit| (hit.row, hit.start) <= position);
            self.hits.get(index).or(self.hits.first()).copied()
        } else {
            let index = self
                .hits
                .partition_point(|hit| (hit.row, hit.start) < position);
            if index == 0 {
                self.hits.last().copied()
            } else {
                self.hits.get(index - 1).copied()
            }
        }
    }
}

/// 转换 Vim 常用搜索语法，再按日志行查找。
fn compile(query: &str) -> Result<Regex> {
    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Magic,
        VeryMagic,
        NoMagic,
        Literal,
    }

    let mut mode = Mode::Magic;
    let mut insensitive = false;
    let mut in_class = false;
    let mut source = String::new();
    let mut chars = query.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let Some(next) = chars.next() else {
                bail!("模式以反斜杠结尾")
            };
            match next {
                'v' if !in_class => mode = Mode::VeryMagic,
                'm' if !in_class => mode = Mode::Magic,
                'M' if !in_class => mode = Mode::NoMagic,
                'V' if !in_class => mode = Mode::Literal,
                'c' | 'C' if !in_class => insensitive = next == 'c',
                '<' if !in_class => source.push_str(r"\b{start}"),
                '>' if !in_class => source.push_str(r"\b{end}"),
                '+' | '?' | '|' | '(' | ')'
                    if !in_class && matches!(mode, Mode::Magic | Mode::NoMagic) =>
                {
                    source.push(next);
                }
                '=' if !in_class && matches!(mode, Mode::Magic | Mode::NoMagic) => source.push('?'),
                '{' if !in_class && matches!(mode, Mode::Magic | Mode::NoMagic) => {
                    let Some((repeat, rest)) = chars.as_str().split_once('}') else {
                        bail!("重复次数缺少右括号");
                    };
                    chars = rest.chars();
                    let (repeat, lazy) = repeat
                        .strip_prefix('-')
                        .map_or((repeat, false), |repeat| (repeat, true));
                    if repeat.is_empty() && lazy {
                        source.push('*');
                    } else {
                        source.push('{');
                        if repeat.starts_with(',') {
                            source.push('0');
                        }
                        source.push_str(repeat);
                        source.push('}');
                    }
                    if lazy {
                        source.push('?');
                    }
                }
                '.' | '*' | '[' if !in_class && mode == Mode::NoMagic => {
                    in_class = next == '[';
                    source.push(next);
                }
                'd' | 'D' | 's' | 'S' | 'w' | 'W' | 't' | 'n' | 'r' => {
                    source.push('\\');
                    source.push(next);
                }
                _ => source.push_str(&regex::escape(&next.to_string())),
            }
        } else if in_class {
            source.push(ch);
            in_class = ch != ']';
        } else if mode == Mode::Literal
            || (mode == Mode::NoMagic && !matches!(ch, '^' | '$'))
            || (mode == Mode::Magic && "()+?|{}".contains(ch))
        {
            source.push_str(&regex::escape(&ch.to_string()));
        } else {
            in_class = ch == '[';
            source.push(ch);
        }
    }

    Ok(RegexBuilder::new(&source)
        .case_insensitive(insensitive)
        .build()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_crlf_and_update_partial_match() {
        let mut log = Log::default();
        log.append("one\r", Style::default());
        log.append("\n二", Style::default());
        let mut search = Search::new("二次".into(), &log).unwrap();

        let changed = log.append("次\n\r\nthree", Style::default());
        search.refresh(&log, changed);

        assert_eq!(log.copy(0..=3), "one\n二次\n\nthree");
        assert_eq!(search.on_row(1).len(), 1);
    }

    #[test]
    fn progress_replaces_the_same_row_across_reads() {
        let mut log = Log::default();
        let style = Style::default();
        log.append("starting\r\n10%\r", style);
        let mut search = Search::new("10%".into(), &log).unwrap();
        let mut layout = LogLayout::default();
        layout.reflow(&log, 2);

        let changed = log.append("   \r2", style);
        assert_eq!(log.append("0%\r", style), changed);
        layout.refresh(&log, changed);
        search.refresh(&log, changed);

        assert_eq!(changed, 1);
        assert_eq!(log.end(), 2);
        assert_eq!(log.row(1), Some("20%"));
        assert_eq!(layout.line(layout.len() - 1).unwrap().position(), (1, 2));
        assert!(search.on_row(1).is_empty());

        log.append("   \rfinished\r\n", style);
        assert_eq!(log.copy(0..=2), "starting\nfinished");
        assert_eq!(
            log.bytes,
            log.rows.iter().map(LogLine::bytes).sum::<usize>()
        );
    }

    #[test]
    fn overwrite_preserves_untouched_columns_and_styles() {
        use ratatui::style::Color;

        let mut log = Log::default();
        let red = Style::default().fg(Color::Red);
        let blue = Style::default().fg(Color::Blue);
        log.append("宽cd\r", red);
        log.append("X", blue);
        assert_eq!(log.row(0), Some("X cd"));

        log.append("字", blue);
        let line = log.line(0).unwrap();
        let spans = line.styled(0..line.text.len()).collect::<Vec<_>>();
        assert_eq!(spans, [("X字", blue), ("d", red)]);
        assert_eq!(log.bytes, line.bytes());
    }

    #[test]
    fn vim_patterns_and_same_row_cycle() {
        let mut log = Log::default();
        log.append("ready Ready\nbusy\n", Style::default());
        let search = Search::new(r"\c\<read.\>".into(), &log).unwrap();
        let last = search.next(LogView::default(), true).unwrap();

        assert_eq!((last.row, last.start), (0, 6));
        assert_eq!(
            search.location(LogView {
                row: last.row,
                column: last.start,
                ..LogView::default()
            }),
            (2, 2)
        );
        assert_eq!(search.next(LogView::default(), false).unwrap().start, 6);
        assert!(compile(r"a\{1,3}").unwrap().is_match("aaa"));
    }

    #[test]
    fn wrapping_preserves_logical_rows_and_search_offsets() {
        let mut log = Log::default();
        log.append("ab宽cdef\nend", Style::default());
        let mut layout = LogLayout::default();
        layout.reflow(&log, 4);
        assert_eq!(layout.len(), 3);
        assert_eq!(layout.line(1).unwrap().position(), (0, "ab宽".len()));
        assert_eq!(layout.index((0, "ab宽c".len())), 1);
        assert_eq!(log.copy(0..=0), "ab宽cdef");

        let changed = log.append(" of line", Style::default());
        layout.refresh(&log, changed);
        let mut view = LogView::default();
        view.adjust(&layout, 2);
        assert_eq!(view.row, 1);
        assert_eq!(layout.index((view.row, view.column)), layout.len() - 1);
        assert_eq!(layout.index(view.top), layout.len() - 2);
    }

    #[test]
    fn slicing_colored_logs_keeps_styles_and_plain_copy() {
        use ratatui::style::Color;

        let mut log = Log::default();
        let red = Style::default().fg(Color::Red);
        log.append("prefix ", Style::default());
        log.append("error\nmore", red);
        log.append(" rest", Style::default());

        let display = log.line(1).unwrap().styled(2..6).collect::<Vec<_>>();
        assert_eq!(display, [("re", red), (" r", Style::default())]);
        assert_eq!(log.copy(0..=1), "prefix error\nmore rest");
    }
}
