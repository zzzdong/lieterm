//! 终端画布控件：XML 里写 `<Terminal id="canvas" grow="1"/>`。
//!
//! 控件本体是一个挂载进来的 [`Component`]：图像节点负责显示，被动 `TextInput`
//! 负责接键与 IME。尺寸变化、光栅化与光标闪烁都在 `tick` / `command` 里完成，
//! 宿主只保留标签条与业务编排。

use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use weaveui::dom::{
    Element, FlexDirection, FontSpec, ImageData, ImageFit, ImageQuality, NodeData, PositionType,
    RawCommand,
};
use weaveui::geom::{Color, Edges, Size};
use weaveui::markup::{self, CustomWidget};
use weaveui::widget::{Component, Ctx, WidgetHandle};

use crate::app::{Screen, Shared};
use crate::term::Terminal;

const TIMER_BLINK: u64 = 1;
const TIMER_RELAYOUT: u64 = 2;
const BLINK_SECONDS: f64 = 0.53;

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
    }
}

/// 终端画布：图像 + 捕获面 + 尺寸 / 光栅化 / 光标闪烁。
pub struct TerminalView {
    shared: Arc<Mutex<Shared>>,
    attrs: Vec<(String, String)>,
    image: Element,
    capture: Element,
    last_size: Size,
    last_scale: f64,
    last_cols: usize,
    last_rows: usize,
    last_ime: bool,
    cursor_visible: bool,
}

impl TerminalView {
    /// `attrs` 是 XML 的原始属性表，在 `build` 里合并到根节点。
    pub fn new(shared: Arc<Mutex<Shared>>, attrs: Vec<(String, String)>) -> Self {
        Self {
            shared,
            attrs,
            image: Element::default(),
            capture: Element::default(),
            last_size: Size::new(0.0, 0.0),
            last_scale: -1.0,
            last_cols: 0,
            last_rows: 0,
            last_ime: false,
            cursor_visible: true,
        }
    }

    fn active_terminal(&self) -> Option<Arc<Mutex<Terminal>>> {
        self.shared
            .lock()
            .ok()?
            .active_session()
            .map(|session| Arc::clone(&session.terminal))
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
        cx.edit_visual(self.capture, |visual| visual.background = Color::TRANSPARENT);

        let in_session = self
            .shared
            .lock()
            .map(|shared| shared.screen == Screen::Session)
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
        let RawCommand::Timer { tag, .. } = command else {
            return false;
        };
        match *tag {
            TIMER_RELAYOUT => {
                if let Ok(mut shared) = self.shared.lock() {
                    shared.term_dirty = true;
                }
                true
            }
            TIMER_BLINK => {
                let in_session = self
                    .shared
                    .lock()
                    .map(|shared| shared.screen == Screen::Session)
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
            _ => false,
        }
    }

    fn tick(&mut self, _dt: f64, cx: &mut Ctx<'_>) {
        let (screen, ime, scale, dirty, session_count) = {
            let Ok(mut shared) = self.shared.lock() else {
                return;
            };
            (
                shared.screen,
                shared.ime,
                shared.scale.max(0.01),
                std::mem::take(&mut shared.term_dirty),
                shared.sessions.len(),
            )
        };
        if ime != self.last_ime {
            self.last_ime = ime;
            cx.set_data(self.capture, capture_data(ime));
        }
        if screen != Screen::Session {
            return;
        }
        let Some(terminal) = self.active_terminal() else {
            return;
        };
        let size = cx
            .bounds(self.image)
            .map(|rect| Size::new(rect.width(), rect.height()))
            .unwrap_or_else(|| Size::new(0.0, 0.0));
        if size.width < 1.0 || size.height < 1.0 {
            // `tick` 先于布局：首帧 / 刚重建时还没有可用矩形，补一帧再画。
            cx.wake_in(0.0, TIMER_RELAYOUT);
            return;
        }
        let size_changed = size != self.last_size || scale != self.last_scale;
        if !dirty && !size_changed {
            return;
        }
        let px_width = (size.width * scale).round().max(1.0) as u32;
        let px_height = (size.height * scale).round().max(1.0) as u32;
        let (cols, rows) = terminal
            .lock()
            .map(|terminal| {
                let cell = terminal.cell_width().max(1.0);
                let cols = ((size.width.max(1.0) - 8.0) / cell)
                    .floor()
                    .clamp(20.0, 400.0) as usize;
                let rows = (size.height / terminal.cell_height())
                    .floor()
                    .clamp(6.0, 200.0) as usize;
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
            terminal.render(px_width, px_height, scale, 0.0, 0.0);
            if trace {
                let (history, image_bytes) = terminal.memory_stats();
                eprintln!(
                    "[lieterm] sessions={} history={} image_kb={} image={}x{} received={} screen_lines={} cols={} rows={} render={:.2}ms",
                    session_count,
                    history,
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
