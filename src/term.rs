//! alacritty_terminal 内核 + weaveui 光栅化：终端网格 → 一张 RGBA 位图。
//!
//! 不走 weaveui 的 Component 声明树逐格绘制（那样拿不到单元格背景色），而是自己拼一帧
//! `render::Scene`，用 weaveui 的 VelloPixmapRenderer 光栅化成 RGBA 位图，再经
//! `TerminalView` 挂为 `NodeData::Image`（`ImageFit::Fill`）并只损伤该节点矩形。
//! 字体、颜色、场景 IR 全部复用 weaveui，自有代码只负责终端语义。

use std::sync::{Arc, Mutex};

use alacritty_terminal::{
    event::{Event, EventListener, WindowSize},
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point as GridPoint},
    term::{Config as TermConfig, Term, TermMode, cell::Flags},
    vte::ansi::{Color as AnsiColor, CursorShape, NamedColor, Processor, Rgb},
};
use weaveui::{
    dom::ImageData,
    geom::{Color, Point, rect},
    render::{Element, FillStrokeStyle, Scene, SceneNode, VelloPixmapRenderer},
    text::{
        FontStyle, FontWeight, GenericFamily, RichSpan, TextBaseline, TextStyle, measure_text,
        register_font_generic,
    },
};

pub const DEFAULT_FONT_SIZE: f64 = 14.0;
pub const DEFAULT_CELL_HEIGHT: f64 = 19.0;

/// 终端字体配置：所有会话共用，`LIETERM_FONT` / `LIETERM_FONT_SIZE` 可覆盖。
#[derive(Clone, Debug)]
pub struct FontConfig {
    pub family: String,
    pub cell_width: f64,
    pub font_size: f64,
    pub cell_height: f64,
}

const DEFAULT_BG: [u8; 3] = [0x1c, 0x1c, 0x1c];
const DEFAULT_FG: [u8; 3] = [0xcc, 0xcc, 0xcc];
/// 选区覆盖色：半透明品牌蓝，叠在单元格背景上、文本之下。
const SELECTION_BG: [u8; 4] = [0x42, 0x7a, 0xba, 110];

/// 选区端点：网格绝对行（含回滚，屏幕首行 = `-display_offset`）+ 列。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectionPoint {
    pub line: i32,
    pub column: usize,
}

impl SelectionPoint {
    fn key(self) -> (i32, usize) {
        (self.line, self.column)
    }
}

/// 单个会话保留的回滚行数。alacritty 默认 10000 行，200 列时单个 Term 的网格可达 ~100 MB。
const SCROLLBACK_LINES: usize = 2000;

#[derive(Clone, Copy)]
struct CellView {
    /// 列号（网格位置）。终端必须按列定位，不能依赖文本自然排版。
    col: usize,
    /// 占几格：`WIDE_CHAR` 为 2，其余为 1。
    width: usize,
    ch: char,
    fg: Color,
    bg: Color,
    flags: Flags,
}

/// 注册等宽字体并测量一个字符单元的宽高。
pub fn init_font() -> FontConfig {
    let font_size = std::env::var("LIETERM_FONT_SIZE")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|size| size.is_finite() && *size >= 6.0 && *size <= 72.0)
        .unwrap_or(DEFAULT_FONT_SIZE);
    let cell_height = font_size * (DEFAULT_CELL_HEIGHT / DEFAULT_FONT_SIZE);

    // LIETERM_FONT 可以是字体文件路径（注册为 Lieterm Mono），也可以是系统字体家族名。
    let family = match std::env::var("LIETERM_FONT") {
        Ok(value) if !value.trim().is_empty() => {
            let value = value.trim();
            let path = std::path::PathBuf::from(value);
            if path.exists() {
                let source = weaveui::text::FontSource::Path(path);
                match register_font_generic(
                    source,
                    Some("Lieterm Mono"),
                    Some(GenericFamily::Monospace),
                ) {
                    Ok(()) => "Lieterm Mono".to_owned(),
                    Err(_) => value.to_owned(),
                }
            } else {
                value.to_owned()
            }
        }
        _ => {
            let mut family = "monospace".to_owned();
            for candidate in [
                "C:/Windows/Fonts/consola.ttf",
                "C:/Windows/Fonts/cascadia.ttf",
                "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
                "/System/Library/Fonts/Menlo.ttc",
            ] {
                if std::path::Path::new(candidate).exists() {
                    let source =
                        weaveui::text::FontSource::Path(std::path::PathBuf::from(candidate));
                    if register_font_generic(
                        source,
                        Some("Lieterm Mono"),
                        Some(GenericFamily::Monospace),
                    )
                    .is_ok()
                    {
                        family = "Lieterm Mono".to_owned();
                        break;
                    }
                }
            }
            family
        }
    };

    let style =
        TextStyle::new(Color::WHITE, font_size, family.clone()).with_line_height(cell_height);
    let sample = "M".repeat(64);
    let measured = measure_text(&[RichSpan::new(sample, style)], None);
    let mut cell_width = measured.size.width / 64.0;
    if !cell_width.is_finite() || cell_width <= 0.0 {
        cell_width = font_size * 0.6;
    }
    FontConfig {
        family,
        cell_width,
        font_size,
        cell_height,
    }
}

/// 终端事件监听：标题（OSC 0 / 2）与需要写回 PTY 的终端查询应答。
///
/// `alacritty_terminal` 在解析到 DA1 / DA2 / DECRQM / 颜色查询 / 文本区尺寸查询时
/// 会同步回调这里；应答必须写回 PTY，否则 fish 等程序会一直等到超时。
#[derive(Clone)]
struct TerminalListener {
    title: Arc<Mutex<Option<String>>>,
    replies: Arc<Mutex<Vec<u8>>>,
    geometry: Arc<Mutex<WindowSize>>,
}

impl TerminalListener {
    fn push_reply(&self, text: &str) {
        if let Ok(mut replies) = self.replies.lock() {
            replies.extend_from_slice(text.as_bytes());
        }
    }
}

impl EventListener for TerminalListener {
    fn send_event(&self, event: Event) {
        match event {
            Event::Title(title) => {
                if let Ok(mut slot) = self.title.lock() {
                    *slot = Some(title);
                }
            }
            Event::ResetTitle => {
                if let Ok(mut slot) = self.title.lock() {
                    *slot = None;
                }
            }
            Event::PtyWrite(text) => self.push_reply(&text),
            Event::ColorRequest(index, formatter) => {
                let color = query_color(index);
                let text = formatter(Rgb {
                    r: color[0],
                    g: color[1],
                    b: color[2],
                });
                self.push_reply(&text);
            }
            Event::TextAreaSizeRequest(formatter) => {
                let size = self.geometry.lock().map_or(
                    WindowSize {
                        num_lines: 24,
                        num_cols: 80,
                        cell_width: 8,
                        cell_height: 16,
                    },
                    |geometry| *geometry,
                );
                let text = formatter(size);
                self.push_reply(&text);
            }
            _ => {}
        }
    }
}

/// 颜色查询应答用的 RGB：0..=255 走调色板，256+ 是前景 / 背景 / 光标。
fn query_color(index: usize) -> [u8; 3] {
    match index {
        0..=255 => indexed_color(index as u8),
        value if value == NamedColor::Foreground as usize => DEFAULT_FG,
        value if value == NamedColor::Background as usize => DEFAULT_BG,
        value if value == NamedColor::Cursor as usize => DEFAULT_FG,
        value if value == NamedColor::BrightForeground as usize => [0xff, 0xff, 0xff],
        value if value == NamedColor::DimForeground as usize => [0x80, 0x80, 0x80],
        _ => DEFAULT_FG,
    }
}

pub struct Terminal {
    term: Term<TerminalListener>,
    parser: Processor,
    renderer: VelloPixmapRenderer,
    font: FontConfig,

    cols: usize,
    rows: usize,
    image: Option<ImageData>,
    /// 跨帧复用的行缓冲（不清空分配容量）。
    row_buffer: Vec<Vec<CellView>>,
    title: Arc<Mutex<Option<String>>>,
    /// 解析终端输出时产生的写回 PTY 的字节（DA / 颜色 / 尺寸查询应答）。
    replies: Arc<Mutex<Vec<u8>>>,
    /// 供文本区像素尺寸查询使用的当前网格与单元格尺寸。
    geometry: Arc<Mutex<WindowSize>>,
    cursor_visible: bool,
    received: usize,
    /// 字形墨迹带相对格顶的偏移与高度（逻辑像素）：光标按它画，避免块光标比字高。
    text_top: f64,
    text_height: f64,
    /// 鼠标选区（按下的锚点 + 当前焦点）；两端都按网格绝对行记录。
    selection: Option<(SelectionPoint, SelectionPoint)>,
}

impl Terminal {
    pub fn new(cols: usize, rows: usize, font: FontConfig) -> Self {
        let size = TermSize { cols, rows };
        let title = Arc::new(Mutex::new(None));
        let replies = Arc::new(Mutex::new(Vec::new()));
        let geometry = Arc::new(Mutex::new(WindowSize {
            num_lines: rows.min(u16::MAX as usize) as u16,
            num_cols: cols.min(u16::MAX as usize) as u16,
            cell_width: font.cell_width.round().clamp(1.0, f64::from(u16::MAX)) as u16,
            cell_height: font.cell_height.round().clamp(1.0, f64::from(u16::MAX)) as u16,
        }));
        let term = Term::new(
            TermConfig {
                scrolling_history: SCROLLBACK_LINES,
                ..TermConfig::default()
            },
            &size,
            TerminalListener {
                title: Arc::clone(&title),
                replies: Arc::clone(&replies),
                geometry: Arc::clone(&geometry),
            },
        );
        Self {
            term,
            parser: Processor::new(),
            renderer: VelloPixmapRenderer::new(1, 1).with_background(weaveui::geom::Color::rgb(
                DEFAULT_BG[0],
                DEFAULT_BG[1],
                DEFAULT_BG[2],
            )),
            font,

            cols,
            rows,
            image: None,
            row_buffer: Vec::new(),
            title,
            replies,
            geometry,
            cursor_visible: true,
            received: 0,
            text_top: 0.0,
            text_height: 0.0,
            selection: None,
        }
        .with_text_metrics()
    }

    /// 量一次字形墨迹带：光标 / 选区的高度与纵向位置都按它算。
    fn with_text_metrics(mut self) -> Self {
        let style = TextStyle::new(Color::WHITE, self.font.font_size, self.font.family.clone())
            .with_line_height(self.font.cell_height)
            .with_baseline(TextBaseline::Top);
        let metrics = measure_text(&[RichSpan::new("M", style)], None).metrics;
        let top = (metrics.alphabetic_baseline - metrics.em_height_ascent).max(0.0);
        let height = (metrics.em_height_ascent + metrics.em_height_descent).max(1.0);
        self.text_top = top;
        self.text_height = height.min((self.font.cell_height - top).max(1.0));
        self
    }

    pub fn font(&self) -> &FontConfig {
        &self.font
    }

    pub fn cell_height(&self) -> f64 {
        self.font.cell_height
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn cell_width(&self) -> f64 {
        self.font.cell_width
    }

    /// 远程标题（OSC 0/2）；没有设置过时回退到 `lieterm`。
    pub fn title(&self) -> String {
        self.title
            .lock()
            .ok()
            .and_then(|title| title.clone())
            .unwrap_or_else(|| "lieterm".to_owned())
    }

    /// 光标闪烁相位（`false` 时本帧不画光标）。
    pub fn set_cursor_visible(&mut self, visible: bool) {
        self.cursor_visible = visible;
    }

    pub fn image(&self) -> Option<ImageData> {
        self.image.clone()
    }

    /// 推进终端解析器，返回这段输出里需要写回 PTY 的查询应答（可能为空）。
    ///
    /// `alacritty_terminal` 已覆盖 DA1/DA2、颜色与尺寸查询；光标位置查询（DSR `CSI 6 n`）
    /// 上游不处理，这里在喂给解析器前按位置切分，回 `CSI row ; col R`。
    pub fn advance(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.received += bytes.len();
        let mut out = Vec::new();
        let mut rest = bytes;
        while let Some(pos) = rest.windows(4).position(|window| window == b"\x1b[6n") {
            self.parser.advance(&mut self.term, &rest[..pos]);
            let display_offset = self.term.grid().display_offset() as i32;
            let row = (self.term.grid().cursor.point.line.0 + display_offset + 1)
                .clamp(1, self.rows as i32);
            let col =
                (self.term.grid().cursor.point.column.0 as i32 + 1).clamp(1, self.cols as i32);
            out.extend_from_slice(format!("\x1b[{row};{col}R").as_bytes());
            rest = &rest[pos + 4..];
        }
        self.parser.advance(&mut self.term, rest);
        if let Ok(mut replies) = self.replies.lock() {
            out.extend_from_slice(&replies);
            replies.clear();
        }
        out
    }

    /// 累计收到的字节数（诊断用）。
    pub fn received(&self) -> usize {
        self.received
    }

    /// 回滚行数与当前位图字节数（诊断用）。
    pub fn memory_stats(&self) -> (usize, usize) {
        (
            self.term.grid().history_size(),
            self.image.as_ref().map_or(0, |image| image.pixels.len()),
        )
    }

    /// 终端显示的行数（诊断用）。
    pub fn screen_lines(&self) -> usize {
        self.term.grid().screen_lines()
    }

    pub fn scroll(&mut self, lines: i32) {
        self.term.scroll_display(Scroll::Delta(lines));
    }

    /// 当前回滚偏移（0 = 停在屏幕底部，正 = 向上翻）。
    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    /// 逻辑坐标（相对画面左上角）落到哪个格：行是网格绝对行，滚动后依然对得上。
    #[must_use]
    pub fn position_at(&self, x: f64, y: f64) -> SelectionPoint {
        let cell_w = self.font.cell_width.max(1.0);
        let cell_h = self.font.cell_height.max(1.0);
        let column = ((x.max(0.0) / cell_w).floor() as usize).min(self.cols.saturating_sub(1));
        let screen_row = ((y.max(0.0) / cell_h).floor() as usize).min(self.rows.saturating_sub(1));
        let offset = self.term.grid().display_offset() as i32;
        SelectionPoint {
            line: screen_row as i32 - offset,
            column,
        }
    }

    /// 按下：开始一段新选区。
    pub fn begin_selection(&mut self, point: SelectionPoint) {
        self.selection = Some((point, point));
    }

    /// 拖动：把焦点端点移到新位置。
    pub fn extend_selection(&mut self, point: SelectionPoint) {
        if let Some((_, focus)) = &mut self.selection {
            *focus = point;
        }
    }

    /// 抬起：单击（锚点等于焦点）不留选区。
    pub fn finish_selection(&mut self) {
        if let Some((anchor, focus)) = self.selection
            && anchor == focus
        {
            self.selection = None;
        }
    }

    pub fn has_selection(&self) -> bool {
        self.selection_range().is_some()
    }

    /// 全选：从最早的回滚行选到最后一个有内容的单元格（避免把尾部空行也选进来）。
    pub fn select_all(&mut self) {
        let history = self.term.grid().history_size() as i32;
        let last_row = self.rows as i32 - 1;
        let mut end = None;
        'lines: for line in (-history..=last_row).rev() {
            let row = &self.term.grid()[Line(line)];
            for col in (0..self.cols).rev() {
                if row[Column(col)].c != ' ' {
                    end = Some(SelectionPoint { line, column: col });
                    break 'lines;
                }
            }
        }
        self.selection = end.map(|end| {
            (
                SelectionPoint {
                    line: -history,
                    column: 0,
                },
                end,
            )
        });
    }

    /// 终端是否开启了 bracketed paste（DECSET 2004）。
    pub fn bracketed_paste_enabled(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    /// 选区的可读文本（按行拼接，末尾空白裁掉）。
    #[must_use]
    pub fn selection_text(&self) -> String {
        let Some((start, end)) = self.selection_range() else {
            return String::new();
        };
        let history = self.term.grid().history_size() as i32;
        let last = self.rows as i32 - 1;
        let clamp = |line: i32| line.clamp(-history, last);
        self.term.bounds_to_string(
            GridPoint::new(Line(clamp(start.line)), Column(start.column)),
            GridPoint::new(Line(clamp(end.line)), Column(end.column)),
        )
    }

    /// 归一化的选区（阅读顺序：起点在前）。
    fn selection_range(&self) -> Option<(SelectionPoint, SelectionPoint)> {
        let (a, b) = self.selection?;
        Some(if a.key() <= b.key() { (a, b) } else { (b, a) })
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        if cols == self.cols && rows == self.rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        let size = TermSize { cols, rows };
        if let Ok(mut geometry) = self.geometry.lock() {
            geometry.num_cols = cols.min(u16::MAX as usize) as u16;
            geometry.num_lines = rows.min(u16::MAX as usize) as u16;
        }
        self.term.resize(size);
    }

    /// 按设备像素重画整屏；`scale` 是逻辑像素到设备像素的比例。
    pub fn render(&mut self, px_width: u32, px_height: u32, scale: f64) {
        let px_width = px_width.max(1);
        let px_height = px_height.max(1);
        let cw = (self.font.cell_width * scale).max(1.0);
        let ch = (self.font.cell_height * scale).max(1.0);
        let font_size = self.font.font_size * scale;
        let base = TextStyle::new(
            Color::rgb(DEFAULT_FG[0], DEFAULT_FG[1], DEFAULT_FG[2]),
            font_size,
            self.font.family.clone(),
        )
        .with_line_height(ch)
        .with_baseline(TextBaseline::Top);

        let mut scene = Scene::new(px_width as f64, px_height as f64);
        scene.background = Color::rgb(DEFAULT_BG[0], DEFAULT_BG[1], DEFAULT_BG[2]);
        let bg_color = scene.background;

        let content = self.term.renderable_content();
        let visible_rows = self.term.grid().screen_lines().min(self.rows);
        let offset = content.display_offset;
        let selection = self.selection_range();
        self.row_buffer.clear();
        self.row_buffer
            .resize_with(visible_rows, || Vec::with_capacity(self.cols));
        let rows = &mut self.row_buffer;
        for indexed in content.display_iter {
            let row = indexed.point.line.0 + offset as i32;
            let col = indexed.point.column.0;
            if row < 0 || row as usize >= visible_rows || col >= self.cols {
                continue;
            }
            let cell = indexed.cell;
            let flags = cell.flags;
            // `Flags::contains(A | B)` 要求**同时**包含两个 flag；宽字符的填充格只有
            // 其中一个，必须用 `intersects`，否则每个 CJK 后面都会多画一个空格格。
            if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                continue;
            }
            let mut fg = to_color(cell.fg, DEFAULT_FG);
            let mut bg = to_color(cell.bg, DEFAULT_BG);
            if flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if flags.contains(Flags::DIM) && !flags.contains(Flags::DIM_BOLD) {
                fg = blend(fg, bg, 0.5);
            }
            let ch = if flags.contains(Flags::HIDDEN) {
                ' '
            } else {
                cell.c
            };
            let width = if flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };
            rows[row as usize].push(CellView {
                col,
                width,
                ch,
                fg,
                bg,
                flags,
            });
        }

        for (row_index, cells) in rows.iter().enumerate() {
            let y = row_index as f64 * ch;
            // 背景：按**列位置**合并相邻同色（宽字符占两格），避免每格一个图元。
            let mut start = 0usize;
            while start < cells.len() {
                let color = cells[start].bg;
                let mut end = start + 1;
                while end < cells.len()
                    && cells[end].bg == color
                    && cells[end].col == cells[end - 1].col + cells[end - 1].width
                {
                    end += 1;
                }
                if color != bg_color {
                    // `geom::rect` 是「左上角 + 宽高」，不是 min/max。
                    let first = &cells[start];
                    let last = &cells[end - 1];
                    let x = first.col as f64 * cw;
                    let width = (last.col + last.width - first.col) as f64 * cw;
                    let area = rect(x, y, width, ch);
                    scene.push_node(SceneNode::new(Element::rect(
                        area,
                        FillStrokeStyle::fill(color),
                    )));
                }
                start = end;
            }

            // 选区：压在单元格背景上、文本之下，按行裁出区间。
            if let Some((first, last)) = selection {
                let line = row_index as i32 - offset as i32;
                if line >= first.line && line <= last.line {
                    let from = if line == first.line { first.column } else { 0 };
                    let to = if line == last.line {
                        last.column
                    } else {
                        self.cols.saturating_sub(1)
                    };
                    if to >= from {
                        let color = Color::rgba(
                            SELECTION_BG[0],
                            SELECTION_BG[1],
                            SELECTION_BG[2],
                            SELECTION_BG[3],
                        );
                        let area = rect(from as f64 * cw, y, (to - from + 1) as f64 * cw, ch);
                        scene.push_node(SceneNode::new(Element::rect(
                            area,
                            FillStrokeStyle::fill(color),
                        )));
                    }
                }
            }

            // 前景：**按列定位**，不依赖整行文本的自然排版：
            // - 宽字符单独成段，起点 = col × cw（字形 advance 与两格网格的差不会累积）；
            // - 窄字符按"列连续 + 同色同属性"成段，段起点同样是 col × cw。
            // 这样 CJK 与后续 ASCII 始终落在各自的格子里。
            let mut index = 0usize;
            while index < cells.len() {
                let cell = cells[index];
                if cell.width > 1 {
                    let style = cell_style(&base, cell.fg, cell.flags);
                    scene.push_node(SceneNode::new(Element::rich_text(
                        vec![RichSpan::new(cell.ch.to_string(), style)],
                        Point::new(cell.col as f64 * cw, y),
                        base.clone(),
                    )));
                    index += 1;
                    continue;
                }

                let start = index;
                let mut text = String::new();
                while index < cells.len()
                    && cells[index].width == 1
                    && cells[index].fg == cell.fg
                    && cells[index].flags == cell.flags
                    && (index == start
                        || cells[index].col == cells[index - 1].col + cells[index - 1].width)
                {
                    text.push(cells[index].ch);
                    index += 1;
                }
                let style = cell_style(&base, cell.fg, cell.flags);
                scene.push_node(SceneNode::new(Element::rich_text(
                    vec![RichSpan::new(text, style)],
                    Point::new(cells[start].col as f64 * cw, y),
                    base.clone(),
                )));
            }
        }

        let cursor = content.cursor;
        if self.cursor_visible && cursor.shape != CursorShape::Hidden {
            let row = cursor.point.line.0 + offset as i32;
            if row >= 0 && (row as usize) < visible_rows {
                let x = cursor.point.column.0 as f64 * cw;
                // 光标按字形墨迹带（而不是整格）画：块光标不该比文字高、也不该偏下。
                let ink_top = row as f64 * ch + self.text_top * scale;
                let ink_height = (self.text_height * scale).max(1.0);
                let area = match cursor.shape {
                    CursorShape::Underline => {
                        rect(x, ink_top + ink_height - 2.0 * scale, cw, 2.0 * scale)
                    }
                    CursorShape::Beam => rect(x, ink_top, 2.0 * scale, ink_height),
                    _ => rect(x, ink_top, cw, ink_height),
                };
                let color = Color::rgba(DEFAULT_FG[0], DEFAULT_FG[1], DEFAULT_FG[2], 160);
                scene.push_node(SceneNode::new(Element::rect(
                    area,
                    FillStrokeStyle::fill(color),
                )));
            }
        }

        self.renderer.resize(px_width, px_height);
        let pixmap = self.renderer.render_scene_to_pixmap(&scene);
        // 像素缓冲是 `Arc<[u8]>`：直接取走，不再整屏复制一次。
        self.image = ImageData::new(px_width, px_height, pixmap.into_pixels());
    }
}

struct TermSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

fn cell_style(base: &TextStyle, color: Color, flags: Flags) -> TextStyle {
    let mut style = TextStyle {
        color,
        ..base.clone()
    };
    if flags.contains(Flags::BOLD) {
        style.font_weight = FontWeight::Bold;
    }
    if flags.contains(Flags::ITALIC) {
        style.font_style = FontStyle::Italic;
    }
    if flags.intersects(Flags::ALL_UNDERLINES) {
        style.underline = true;
    }
    if flags.contains(Flags::STRIKEOUT) {
        style.strikethrough = true;
    }
    style
}

fn blend(fg: Color, bg: Color, alpha: f64) -> Color {
    let a = fg.to_array();
    let b = bg.to_array();
    let mix = |x: u8, y: u8| (x as f64 * alpha + y as f64 * (1.0 - alpha)).round() as u8;
    Color::rgb(mix(a[0], b[0]), mix(a[1], b[1]), mix(a[2], b[2]))
}

fn to_color(color: AnsiColor, default: [u8; 3]) -> Color {
    fn array(rgb: [u8; 3]) -> Color {
        Color::rgb(rgb[0], rgb[1], rgb[2])
    }
    match color {
        AnsiColor::Spec(Rgb { r, g, b }) => Color::rgb(r, g, b),
        AnsiColor::Indexed(index) => array(indexed_color(index)),
        AnsiColor::Named(named) => array(named_color(named, default)),
    }
}

const PALETTE: [[u8; 3]; 16] = [
    [0x1c, 0x1c, 0x1c],
    [0xb5, 0x47, 0x47],
    [0x6e, 0x9e, 0x50],
    [0xc5, 0x96, 0x40],
    [0x42, 0x7a, 0xba],
    [0xac, 0x71, 0x9a],
    [0x39, 0xaa, 0xb2],
    [0xbe, 0xbe, 0xbe],
    [0x5c, 0x5c, 0x5c],
    [0xdf, 0x74, 0x74],
    [0x98, 0xc5, 0x6e],
    [0xea, 0xbc, 0x5a],
    [0x6e, 0x9e, 0xd9],
    [0xcb, 0x94, 0xba],
    [0x66, 0xcd, 0xcd],
    [0xf1, 0xf1, 0xf1],
];

fn named_color(named: NamedColor, default: [u8; 3]) -> [u8; 3] {
    let index = match named {
        NamedColor::Black => 0,
        NamedColor::Red => 1,
        NamedColor::Green => 2,
        NamedColor::Yellow => 3,
        NamedColor::Blue => 4,
        NamedColor::Magenta => 5,
        NamedColor::Cyan => 6,
        NamedColor::White => 7,
        NamedColor::BrightBlack => 8,
        NamedColor::BrightRed => 9,
        NamedColor::BrightGreen => 10,
        NamedColor::BrightYellow => 11,
        NamedColor::BrightBlue => 12,
        NamedColor::BrightMagenta => 13,
        NamedColor::BrightCyan => 14,
        NamedColor::BrightWhite => 15,
        NamedColor::Foreground | NamedColor::BrightForeground => return default,
        NamedColor::Background => return DEFAULT_BG,
        NamedColor::Cursor => return DEFAULT_FG,
        NamedColor::DimBlack => 8,
        NamedColor::DimRed => 1,
        NamedColor::DimGreen => 2,
        NamedColor::DimYellow => 3,
        NamedColor::DimBlue => 4,
        NamedColor::DimMagenta => 5,
        NamedColor::DimCyan => 6,
        NamedColor::DimWhite => 7,
        NamedColor::DimForeground => return [0x80, 0x80, 0x80],
    };
    PALETTE[index as usize]
}

fn indexed_color(index: u8) -> [u8; 3] {
    match index {
        0..=15 => PALETTE[index as usize],
        16..=231 => {
            let n = index - 16;
            let levels = [0u8, 95, 135, 175, 215, 255];
            [
                levels[(n / 36) as usize],
                levels[((n % 36) / 6) as usize],
                levels[(n % 6) as usize],
            ]
        }
        232..=255 => {
            let v = 8 + (index - 232) * 10;
            [v, v, v]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_font(cell_width: f64) -> FontConfig {
        FontConfig {
            family: "monospace".to_owned(),
            cell_width,
            font_size: DEFAULT_FONT_SIZE,
            cell_height: DEFAULT_CELL_HEIGHT,
        }
    }

    #[test]
    fn replies_to_primary_and_secondary_device_attributes() {
        let mut term = Terminal::new(20, 5, test_font(8.0));
        assert_eq!(term.advance(b"\x1b[c"), b"\x1b[?6c".to_vec());
        assert_eq!(term.advance(b"\x1b[0c"), b"\x1b[?6c".to_vec());
        let secondary = term.advance(b"\x1b[>c");
        assert!(
            secondary.starts_with(b"\x1b[>0;") && secondary.ends_with(b";1c"),
            "DA2 应答应带版本号: {:?}",
            String::from_utf8_lossy(&secondary)
        );
    }

    #[test]
    fn replies_to_color_and_text_area_size_queries() {
        let mut term = Terminal::new(20, 5, test_font(8.0));
        let background = term.advance(b"\x1b]11;?\x07");
        assert_eq!(
            background,
            b"\x1b]11;rgb:1c1c/1c1c/1c1c\x07".to_vec(),
            "OSC 11 背景色查询应按当前配色应答"
        );
        let size = term.advance(b"\x1b[14t");
        let cell_height = DEFAULT_CELL_HEIGHT.round() as usize;
        assert_eq!(
            size,
            format!("\x1b[4;{};{}t", 5 * cell_height, 20 * 8).into_bytes(),
            "文本区像素尺寸查询应按网格 × 单元格尺寸应答"
        );
    }

    #[test]
    fn replies_to_cursor_position_query() {
        let mut term = Terminal::new(20, 5, test_font(8.0));
        let reply = term.advance(b"abc\x1b[6n");
        assert_eq!(reply, b"\x1b[1;4R".to_vec());
        let reply = term.advance(b"\x1b[2;3H\x1b[6n");
        assert_eq!(reply, b"\x1b[2;3R".to_vec());
    }

    #[test]
    fn replies_are_drained_and_do_not_leak_between_chunks() {
        let mut term = Terminal::new(20, 5, test_font(8.0));
        assert!(term.advance(b"plain output").is_empty());
        assert_eq!(term.advance(b"before\x1b[cafter"), b"\x1b[?6c".to_vec());
        assert!(term.advance(b"more plain").is_empty());
    }

    #[test]
    fn ansi_palette_is_stable() {
        assert_eq!(
            to_color(AnsiColor::Named(NamedColor::Red), DEFAULT_FG),
            Color::rgb(0xb5, 0x47, 0x47)
        );
        assert_eq!(
            to_color(AnsiColor::Indexed(16), DEFAULT_FG),
            Color::rgb(0, 0, 0)
        );
        assert_eq!(
            to_color(AnsiColor::Indexed(255), DEFAULT_FG),
            Color::rgb(238, 238, 238)
        );
    }

    #[test]
    fn scrollback_is_bounded() {
        let mut term = Terminal::new(
            20,
            5,
            FontConfig {
                family: "monospace".to_owned(),
                cell_width: 8.0,
                font_size: DEFAULT_FONT_SIZE,
                cell_height: DEFAULT_CELL_HEIGHT,
            },
        );
        let mut bytes = Vec::new();
        for index in 0..(SCROLLBACK_LINES + 500) {
            bytes.extend_from_slice(format!("line {index}\r\n").as_bytes());
        }
        term.advance(&bytes);
        let (history, _) = term.memory_stats();
        assert!(history > 0, "确实产生了回滚");
        assert!(
            history <= SCROLLBACK_LINES,
            "history={history} 不应超过 {SCROLLBACK_LINES}"
        );
    }

    #[test]
    fn row_buffer_capacity_is_reused() {
        let mut term = Terminal::new(80, 24, test_font(8.0));
        term.render(960, 640, 1.0);
        let capacity: usize = term.row_buffer.iter().map(Vec::capacity).sum();
        assert!(capacity > 0, "行缓冲已分配");
        term.render(960, 640, 1.0);
        let after: usize = term.row_buffer.iter().map(Vec::capacity).sum();
        assert_eq!(after, capacity, "重复渲染不重新分配行缓冲");
    }

    #[test]
    fn terminal_advances_vte_bytes() {
        let cw = 8.0;
        let mut term = Terminal::new(20, 5, test_font(cw));
        term.advance(b"\x1b[1;32mgreen\x1b[0m plain\r\nworld\x1b[41mRED\x1b[0m");
        term.render(800, 400, 1.0);
        let image = term.image().expect("渲染出位图");
        assert_eq!((image.width, image.height), (800, 400));
    }

    #[test]
    fn selection_text_covers_dragged_cells() {
        let mut term = Terminal::new(20, 5, test_font(8.0));
        term.advance(b"hello world\r\nsecond line");

        // 从 (0,0) 拖到第 0 行第 4 列：两端都含，得到 "hello"。
        let start = term.position_at(0.0, 0.0);
        term.begin_selection(start);
        term.extend_selection(term.position_at(4.0 * 8.0 + 1.0, 1.0));
        assert!(term.has_selection());
        assert_eq!(term.selection_text(), "hello");

        // 反向拖选归一化到同一段。
        let start = term.position_at(4.0 * 8.0 + 1.0, 1.0);
        term.begin_selection(start);
        term.extend_selection(term.position_at(0.0, 0.0));
        assert_eq!(term.selection_text(), "hello");

        // 单击（锚点等于焦点）不留选区。
        let point = term.position_at(0.0, 0.0);
        term.begin_selection(point);
        term.finish_selection();
        assert!(!term.has_selection());
        assert_eq!(term.selection_text(), "");
    }

    #[test]
    fn select_all_covers_lines_without_trailing_blank_rows() {
        let mut term = Terminal::new(20, 5, test_font(8.0));
        term.advance(b"hello world\r\nsecond line");
        term.select_all();
        assert!(term.has_selection());
        assert_eq!(term.selection_text(), "hello world\nsecond line");
    }

    #[test]
    fn cursor_ink_box_stays_inside_the_cell() {
        let term = Terminal::new(20, 5, test_font(8.0));
        assert!(term.text_top >= 0.0, "墨迹带不能高过格顶");
        assert!(term.text_height > 1.0, "墨迹带要有高度");
        assert!(
            term.text_top + term.text_height <= DEFAULT_CELL_HEIGHT + 0.001,
            "墨迹带不能超出单元格：top={} height={}",
            term.text_top,
            term.text_height
        );
    }
}
