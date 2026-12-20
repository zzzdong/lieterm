//! 终端画布控件：XML 里写 `<Terminal id="canvas" grow="1"/>`。
//!
//! 控件本体是一个挂载进来的 [`Component`]：图像节点负责显示，被动 `TextInput`
//! 负责接键与 IME。尺寸变化、光栅化与光标闪烁都在 `tick` / `command` 里完成，
//! 宿主只保留标签条与业务编排。
//!
//! 键盘与滚轮只在本控件拥有被动捕获面时才会收到（框架把旁路命令投给捕获面的
//! owner），因此这里就是终端输入的唯一入口：输入框、对话框等其它控件的未消费
//! 按键不会被误发到远端。

use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use weaveui::dom::{
    Display, Element, EventFlow, FlexDirection, FontSpec, ImageData, ImageFit, ImageQuality,
    NodeData, PointerButton, PositionType, RawCommand, UiEvent, UiEventKind, WidgetId,
};
use weaveui::geom::{Color, Edges, Size};
use weaveui::markup::{self, CustomWidget};
use weaveui::widget::{Component, Ctx, MenuItem, MenuItemAction, WidgetHandle};

use crate::app::UiEvent as BackendEvent;
use crate::keys;
use crate::session::Shared;
use crate::term::Terminal;

const TIMER_BLINK: u64 = 1;
const BLINK_SECONDS: f64 = 0.53;
/// 有选区时终端右键菜单：顺序 复制 / 粘贴 / 选择全部。
const MENU_WITH_SELECTION: [&str; 3] = ["复制", "粘贴", "选择全部"];
/// 无选区时「复制」不出现。
const MENU_PLAIN: [&str; 2] = ["粘贴", "选择全部"];
/// 终端最小/最大列数（字符网格宽度）。
const TERM_MIN_COLS: f64 = 20.0;
const TERM_MAX_COLS: f64 = 400.0;
/// 终端最小/最大行数（字符网格高度）。
const TERM_MIN_ROWS: f64 = 6.0;
const TERM_MAX_ROWS: f64 = 200.0;

/// 被动键盘捕获面：字段固定，只有 IME 开关随 `Shared` 变化。
fn capture_data(ime: bool) -> NodeData {
    NodeData::TextInput {
        initial: "".into(),
        placeholder: "".into(),
        font: FontSpec::default(),
        multiline: false,
        secure: false,
        placeholder_color: None,
        selection_color: None,
        passive: true,
        ime,
        // 终端右键由自身上下文菜单处理，不要叠加编辑菜单。
        context_menu: false,
    }
}

/// 终端画布：图像 + 捕获面 + 尺寸 / 光栅化 / 光标闪烁。
pub struct TerminalView {
    shared: Arc<Mutex<Shared>>,
    attrs: Vec<(String, String)>,
    root: Element,
    image: Element,
    capture: Element,
    /// 终端右键菜单：有选区时含「复制」，无选区时不显示该项。
    menu_selection: Option<MenuItem>,
    menu_plain: Option<MenuItem>,
    last_size: Size,
    last_scale: f64,
    last_cols: usize,
    last_rows: usize,
    last_ime: bool,
    visible: bool,
    cursor_visible: bool,
    /// 正在拖选：按下后在捕获面上移动，抬起结束。
    dragging: bool,
    /// 有待画内容（终端数据到达 / 选区变化 / 重建后首次绘制）。
    pending_draw: bool,
}

impl TerminalView {
    /// `attrs` 是 XML 的原始属性表，在 `build` 里合并到根节点。
    pub fn new(shared: Arc<Mutex<Shared>>, attrs: Vec<(String, String)>) -> Self {
        Self {
            shared,
            attrs,
            root: Element::default(),
            image: Element::default(),
            capture: Element::default(),
            menu_selection: None,
            menu_plain: None,
            last_size: Size::new(0.0, 0.0),
            last_scale: -1.0,
            last_cols: 0,
            last_rows: 0,
            last_ime: false,
            visible: true,
            cursor_visible: true,
            dragging: false,
            pending_draw: false,
        }
    }

    fn active_terminal(&self) -> Option<Arc<Mutex<Terminal>>> {
        self.shared
            .lock()
            .ok()?
            .active_session()
            .map(|session| Arc::clone(&session.terminal))
    }

    /// 选区变了要让下一帧重画画面。
    fn mark_dirty(&self) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.term_dirty = true;
        }
    }

    /// 把编码好的按键字节写进当前会话的输入通道。
    fn send_input(&self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        if let Ok(shared) = self.shared.lock()
            && let Some(session) = shared.active_session()
            && let Ok(slot) = session.input.lock()
            && let Some(sender) = slot.as_ref()
        {
            let _ = sender.send(BackendEvent::Input(bytes));
        }
    }

    /// 滚轮：正 = 内容上移，按单元格高度换算成回滚行数。
    fn scroll_by(&self, delta: f64) {
        let Some(terminal) = self.active_terminal() else {
            return;
        };
        let Ok(mut terminal) = terminal.lock() else {
            return;
        };
        let lines = (-(delta / terminal.cell_height().max(1.0))).round() as i32;
        if lines == 0 {
            return;
        }
        terminal.scroll(lines);
        drop(terminal);
        self.mark_dirty();
    }

    /// 当前终端选区文本；没有选区（或文本为空）返回 `None`。
    fn selection_text(&self) -> Option<String> {
        let terminal = self.active_terminal()?;
        let terminal = terminal.lock().ok()?;
        terminal
            .has_selection()
            .then(|| terminal.selection_text())
            .filter(|text| !text.is_empty())
    }

    fn copy_selection(&self, cx: &mut Ctx<'_>) {
        if let Some(text) = self.selection_text() {
            cx.set_clipboard(text);
        }
    }

    fn select_all(&self) {
        if let Some(terminal) = self.active_terminal()
            && let Ok(mut terminal) = terminal.lock()
        {
            terminal.select_all();
        }
        self.mark_dirty();
    }

    /// 读取剪贴板并按 bracketed paste 模式编码后写入当前会话输入。
    fn paste_clipboard(&self) {
        let Some(text) = read_clipboard_text() else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let bracketed = self
            .active_terminal()
            .and_then(|terminal| {
                terminal
                    .lock()
                    .ok()
                    .map(|terminal| terminal.bracketed_paste_enabled())
            })
            .unwrap_or(false);
        self.send_input(paste_bytes(&text, bracketed));
    }
}

/// 终端粘贴编码：普通模式把换行归一成 `\r`；bracketed paste 保留原文并包上
/// DECSET 2004 起止序列，让 shell 把多行内容当作一次粘贴处理。
fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        let mut bytes = Vec::with_capacity(text.len() + 12);
        bytes.extend_from_slice(b"\x1b[200~");
        bytes.extend_from_slice(text.as_bytes());
        bytes.extend_from_slice(b"\x1b[201~");
        return bytes;
    }
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                normalized.push('\r');
            }
            '\n' => normalized.push('\r'),
            _ => normalized.push(ch),
        }
    }
    normalized.into_bytes()
}

#[cfg(test)]
thread_local! {
    static TEST_CLIPBOARD: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_clipboard(text: Option<&str>) {
    TEST_CLIPBOARD.with(|slot| *slot.borrow_mut() = text.map(str::to_owned));
}

fn read_clipboard_text() -> Option<String> {
    #[cfg(test)]
    {
        TEST_CLIPBOARD.with(|slot| slot.borrow().clone())
    }
    #[cfg(not(test))]
    {
        arboard::Clipboard::new().ok()?.get_text().ok()
    }
}

impl Component for TerminalView {
    fn build(&mut self, cx: &mut Ctx<'_>) -> Element {
        let root = cx.create(NodeData::Div);
        cx.edit_layout(root, |layout| {
            layout.direction = FlexDirection::Column;
            layout.flex_grow = 1.0;
        });
        markup::apply_attrs(cx, root, &self.attrs);
        self.root = root;

        let placeholder = ImageData::new(1, 1, vec![0, 0, 0, 0]).expect("1×1 透明占位合法");
        self.image = cx.create_child(
            root,
            NodeData::Image {
                data: placeholder,
                fit: ImageFit::Fill,
                quality: ImageQuality::Bilinear,
            },
        );
        cx.edit_layout(self.image, |layout| layout.flex_grow = 1.0);

        let ime = self.shared.lock().map(|shared| shared.ime).unwrap_or(false);
        self.last_ime = ime;
        self.capture = cx.create_child(root, capture_data(ime));
        cx.edit_layout(self.capture, |layout| {
            layout.position = PositionType::Absolute;
            layout.inset = Edges::all(0.0);
        });
        cx.edit_visual(self.capture, |visual| {
            visual.background = Color::TRANSPARENT
        });

        // 右键菜单是程序化上下文菜单：没有可见触发器，不占布局。
        self.menu_selection = Some(MenuItem::build_context(cx, &MENU_WITH_SELECTION));
        self.menu_plain = Some(MenuItem::build_context(cx, &MENU_PLAIN));

        let in_session = self
            .shared
            .lock()
            .map(|shared| shared.screen().shows_terminal())
            .unwrap_or(false);
        if in_session {
            if let Some(terminal) = self.active_terminal()
                && let Ok(mut terminal) = terminal.lock()
            {
                terminal.set_cursor_visible(true);
            }
            cx.wake_in(BLINK_SECONDS, TIMER_BLINK);
        }
        root
    }

    fn command(&mut self, command: &RawCommand, cx: &mut Ctx<'_>) -> bool {
        if let RawCommand::Key {
            name, ctrl, shift, ..
        } = command
            && *ctrl
            && *shift
            && name.eq_ignore_ascii_case("c")
        {
            // Ctrl+Shift+C：有选区就复制，没有就落回普通 Ctrl+C（远端收 ^C）。
            let Some(text) = self.selection_text() else {
                return false;
            };
            cx.set_clipboard(text);
            return true;
        }
        if let RawCommand::ContextClick { key, x, y, .. } = command
            && *key == self.capture
        {
            // 右键菜单落在终端画面：无选区时不显示「复制」项。
            if let Some(menu) = &self.menu_selection {
                menu.close(cx);
            }
            if let Some(menu) = &self.menu_plain {
                menu.close(cx);
            }
            let has_selection = self.selection_text().is_some();
            let menu = if has_selection {
                self.menu_selection.as_ref()
            } else {
                self.menu_plain.as_ref()
            };
            let Some(menu) = menu else {
                return false;
            };
            menu.open_at(cx, *x, *y);
            return true;
        }
        if let RawCommand::Key {
            name,
            text,
            ctrl,
            shift,
            alt,
            ..
        } = command
        {
            self.send_input(keys::encode(name, text.as_deref(), *ctrl, *shift, *alt));
            return true;
        }
        if let RawCommand::Wheel { delta_y, .. } = command {
            self.scroll_by(*delta_y);
            return true;
        }
        let RawCommand::Timer { tag, .. } = command else {
            return false;
        };
        if *tag != TIMER_BLINK {
            return false;
        }
        let in_session = self
            .shared
            .lock()
            .map(|shared| shared.screen().shows_terminal())
            .unwrap_or(false);
        if !in_session {
            return true;
        }
        self.cursor_visible = !self.cursor_visible;
        if let Some(terminal) = self.active_terminal()
            && let Ok(mut terminal) = terminal.lock()
        {
            terminal.set_cursor_visible(self.cursor_visible);
        }
        if let Ok(mut shared) = self.shared.lock() {
            shared.term_dirty = true;
        }
        cx.wake_in(BLINK_SECONDS, TIMER_BLINK);
        true
    }

    fn on_child_action(
        &mut self,
        from: WidgetId,
        action: &mut dyn std::any::Any,
        cx: &mut Ctx<'_>,
    ) -> bool {
        let Some(MenuItemAction::Selected(index)) = action.downcast_ref::<MenuItemAction>() else {
            return false;
        };
        let index = *index;
        let with_selection = self
            .menu_selection
            .as_ref()
            .is_some_and(|menu| menu.handle(cx).id == from);
        let plain = self
            .menu_plain
            .as_ref()
            .is_some_and(|menu| menu.handle(cx).id == from);
        if with_selection {
            match index {
                0 => self.copy_selection(cx),
                1 => self.paste_clipboard(),
                2 => self.select_all(),
                _ => return false,
            }
            true
        } else if plain {
            match index {
                0 => self.paste_clipboard(),
                1 => self.select_all(),
                _ => return false,
            }
            true
        } else {
            false
        }
    }

    fn on(&mut self, event: &UiEvent, cx: &mut Ctx<'_>) -> EventFlow {
        let Some(terminal) = self.active_terminal() else {
            return EventFlow::Pass;
        };
        // 指针是世界坐标，网格换算要减掉画面节点的左上角。
        let (left, top) = cx
            .bounds(self.image)
            .map(|bounds| (bounds.min_x(), bounds.min_y()))
            .unwrap_or((0.0, 0.0));
        let to_point =
            |terminal: &Terminal, x: f64, y: f64| terminal.position_at(x - left, y - top);
        match &event.kind {
            UiEventKind::PointerDown {
                button: PointerButton::Primary,
                x,
                y,
            } => {
                if let Ok(mut terminal) = terminal.lock() {
                    let point = to_point(&terminal, *x, *y);
                    terminal.begin_selection(point);
                }
                self.dragging = true;
                self.mark_dirty();
            }
            UiEventKind::PointerMove { x, y } if self.dragging => {
                if let Ok(mut terminal) = terminal.lock() {
                    let point = to_point(&terminal, *x, *y);
                    terminal.extend_selection(point);
                }
                self.mark_dirty();
            }
            UiEventKind::PointerUp { .. } if self.dragging => {
                self.dragging = false;
                if let Ok(mut terminal) = terminal.lock() {
                    terminal.finish_selection();
                }
                self.mark_dirty();
            }
            _ => {}
        }
        // 选区是叠加层：事件本身不消费，聚焦 / 右键菜单等原语行为照常发生。
        EventFlow::Pass
    }

    fn tick(&mut self, _dt: f64, cx: &mut Ctx<'_>) {
        let (screen, ime, dirty) = {
            let Ok(mut shared) = self.shared.lock() else {
                return;
            };
            (
                shared.screen(),
                shared.ime,
                std::mem::take(&mut shared.term_dirty),
            )
        };
        if ime != self.last_ime {
            self.last_ime = ime;
            cx.set_data(self.capture, capture_data(ime));
        }
        // 连接中 / 失败时不显示空白画布，由外壳的空态区接管这块空间。
        let visible = screen.shows_terminal();
        if visible != self.visible {
            self.visible = visible;
            cx.edit_layout(self.root, |layout| {
                layout.display = if visible {
                    Display::Flex
                } else {
                    Display::None
                };
            });
            if visible {
                self.pending_draw = true;
            }
        }
        if !visible {
            self.pending_draw = false;
            return;
        }
        if dirty {
            self.pending_draw = true;
        }
        // tick 先于布局：带 bounds 的绘制挪到布局后回调。会话内每帧请求——
        // 纯 resize（无新数据）也只有回调里能发现尺寸变化。
        cx.request_after_layout();
    }

    fn after_layout(&mut self, cx: &mut Ctx<'_>) {
        let Some(terminal) = self.active_terminal() else {
            self.pending_draw = false;
            return;
        };
        let (scale, session_count) = {
            let Ok(shared) = self.shared.lock() else {
                return;
            };
            (shared.scale.max(0.01), shared.sessions.len())
        };
        let size = cx
            .bounds(self.image)
            .map(|rect| Size::new(rect.width(), rect.height()))
            .unwrap_or_else(|| Size::new(0.0, 0.0));
        if size.width < 1.0 || size.height < 1.0 {
            // 刚重建但布局仍未给出可用矩形：下一帧布局后再试（等价旧的补帧循环）。
            cx.request_after_layout();
            return;
        }
        let size_changed = size != self.last_size || scale != self.last_scale;
        if !self.pending_draw && !size_changed {
            return;
        }
        self.pending_draw = false;
        let px_width = (size.width * scale).round().max(1.0) as u32;
        let px_height = (size.height * scale).round().max(1.0) as u32;
        let (cols, rows) = terminal
            .lock()
            .map(|terminal| {
                let cell = terminal.cell_width().max(1.0);
                // 向下取整：保证最后一列完整落在矩形内。
                let cols = (size.width.max(1.0) / cell)
                    .floor()
                    .clamp(TERM_MIN_COLS, TERM_MAX_COLS) as usize;
                let rows = (size.height / terminal.cell_height())
                    .floor()
                    .clamp(TERM_MIN_ROWS, TERM_MAX_ROWS) as usize;
                (cols, rows)
            })
            .unwrap_or((80, 24));

        if cols != self.last_cols || rows != self.last_rows {
            if let Ok(mut terminal) = terminal.lock() {
                terminal.resize(cols, rows);
            }
            self.last_cols = cols;
            self.last_rows = rows;
            if let Ok(shared) = self.shared.lock()
                && let Some(session) = shared.active_session()
                && let Ok(slot) = session.input.lock()
                && let Some(sender) = slot.as_ref()
            {
                let _ = sender.send(crate::app::UiEvent::Resize {
                    cols: cols as u32,
                    rows: rows as u32,
                    px_width,
                    px_height,
                });
            }
        }

        let trace = std::env::var_os("LIETERM_TRACE").is_some();
        let started = Instant::now();
        if let Ok(mut terminal) = terminal.lock() {
            terminal.render(px_width, px_height, scale);
            if trace {
                let (history, image_bytes) = terminal.memory_stats();
                eprintln!(
                    "[lieterm] sessions={} history={} offset={} image_kb={} image={}x{} received={} screen_lines={} cols={} rows={} render={:.2}ms",
                    session_count,
                    history,
                    terminal.display_offset(),
                    image_bytes / 1024,
                    px_width,
                    px_height,
                    terminal.received(),
                    terminal.screen_lines(),
                    cols,
                    rows,
                    started.elapsed().as_secs_f64() * 1000.0,
                );
            }
            if let Some(image) = terminal.image() {
                cx.set_data(
                    self.image,
                    NodeData::Image {
                        data: image,
                        fit: ImageFit::Fill,
                        quality: ImageQuality::Bilinear,
                    },
                );
            }
        }
        self.last_size = size;
        self.last_scale = scale;
    }
}

/// 句柄：控件本体是挂载进来的 `Component`，这里只向绑定层暴露根节点。
struct TerminalHandle {
    handle: WidgetHandle,
}

impl CustomWidget for TerminalHandle {
    fn node(&self) -> Element {
        self.handle.root
    }
}

fn factory(shared: Arc<Mutex<Shared>>) -> markup::CustomFactory {
    Rc::new(move |cx, parent, attrs| {
        let view = TerminalView::new(Arc::clone(&shared), attrs.to_vec());
        let handle = cx.mount(parent, view);
        Box::new(TerminalHandle { handle })
    })
}

/// 注册 `<Terminal>` 标签（UI 线程、构建 UI 之前调用）。
pub fn register(shared: Arc<Mutex<Shared>>) {
    markup::register_custom("Terminal", factory(shared));
}
