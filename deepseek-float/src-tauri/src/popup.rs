//! §3：划词工具条窗口（类豆包）。
//!
//! 生命周期：**setup 内常驻创建一次**，之后只 show / hide，
//! 绝不每次弹窗都创建或销毁 —— 反复建/销毁 webview 是 Windows 上
//! WebView2 窗口类反注册 abort（Error 1411/1412）的主要来源。
//!
//! 工具条按钮由**统一提示词列表**（prompts::load）动态渲染：
//!   首行：`[复制] + 前 ≤5 项提示词（内置优先，自定义可占位）+ [⋯]`；
//!   第 6 项起的提示词收进「⋮ 更多」浮层（点 ⋮ 就地扩高展开，选中即关）。
//! 「复制」是特殊动作（写回剪贴板）；其余都是提示词（内置/自定义统一，id 即数据）。
//!
//! 关闭条件：
//!   1) 点了任一动作（复制 / 提示词）→ 动作后立即关闭
//!   2) 点了「⋮」→ 就地展开/收起浮层（不消费选区；点浮层项/设置才关）
//!   3) 点了「设置」→ 打开设置窗口后关闭工具条
//!   4) 点击工具条外的任意处（鼠标钩子 Dismiss）→ 立即关闭
//!   5) 8s 超时自动关闭
//!   6) 显式调用 `hide()`（新的划词覆盖旧的、或抓词失败）

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::{AppHandle, LogicalSize, Manager, PhysicalPosition, WebviewUrl, WebviewWindow};

use crate::{capture, inject};

use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{ShowWindow, SHOW_WINDOW_CMD, SW_HIDE, SW_SHOWNOACTIVATE},
};

pub const POPUP_LABEL: &str = "popup";
/// 首行常驻复制、收藏和最多三项提示词，其余并入「⋮ 更多」浮层。
/// 顺序 = 设置里 prompts.json 的列表顺序（用户可排序）。
const INLINE_MAX: usize = 3;
/// 「⋮ 更多」浮层：每行逻辑高度（行按钮 30 + 间距 2）。
const FLY_ROW_H: f64 = 32.0;
/// 浮层单屏最多显示行数（超出则容器内纵向滚动，避免高度失控顶出屏幕）。
const FLY_MAX_ROWS: usize = 8;

/// 自动关闭时间（team-lead 规定 8s）
pub const POPUP_TIMEOUT_MS: u64 = 8_000;
/// 工具条逻辑高度（紧凑：胶囊上下各留 4px，减少文字外白边）。
const POPUP_LOGICAL_H: f64 = 34.0;
/// 创建窗口时的初始宽度（每次 show 前会 set_size 到按内容估算的宽度）。
const POPUP_DEFAULT_W: f64 = 320.0;
/// 与光标之间的距离（逻辑像素）
const CURSOR_GAP: f64 = 6.0;
/// 工具条宽度范围（逻辑像素）——按内容收缩，超出则横向滚动。
/// MAX_W 收敛到 460，避免提示词较多时工具条「右侧过长」拖到屏幕外。
const MIN_W: f64 = 150.0;
const MAX_W: f64 = 460.0;

/// 本次 show 时的布局现场：供「⋮ 更多」扩高时复用锚点 / 工作区 / scale 重新定位（翻边）。
#[derive(Clone)]
struct LastShow {
    /// 光标锚点（物理像素）。
    anchor: (i32, i32),
    /// 显示器缩放因子。
    scale: f64,
    /// 工作区（物理像素）。
    work: (i32, i32, i32, i32),
    /// show 时的窗口宽（逻辑像素）。
    logical_w: f64,
}
static SHOW_LAST: Mutex<Option<LastShow>> = Mutex::new(None);

/// 每次 show 自增：用于让「在途的 8s 超时」失效，避免旧超时把新弹窗关掉。
static SHOW_GEN: AtomicU64 = AtomicU64::new(0);
/// 触发时抓到的选区文本，等用户在工具条上点按钮时取用。
static PENDING_SESSION: Mutex<crate::selection::ToolbarSelection> =
    Mutex::new(crate::selection::ToolbarSelection::empty());
static POPUP_PAGE: Mutex<crate::selection::PopupPageState> =
    Mutex::new(crate::selection::PopupPageState::empty());
// 与准备阶段推给前端的按钮保持一致；设置保存只影响下一次划词。
static PREPARED_TOOLBAR: Mutex<Option<(u64, f64, usize)>> = Mutex::new(None);
static POPUP_HWND: AtomicIsize = AtomicIsize::new(0);
/// 工具条当前是否可见（供 mousehook 判断「点击是否落在工具条外」以自动隐藏）。
static POPUP_VISIBLE: AtomicBool = AtomicBool::new(false);
/// Last native click classification, packed as process-relative milliseconds plus safe flags.
static LAST_ACTION_CLICK: AtomicU64 = AtomicU64::new(0);
/// 工具条的屏幕矩形（物理像素）(left, top, right, bottom)，show 时更新。
static POPUP_RECT: Mutex<Option<(i32, i32, i32, i32)>> = Mutex::new(None);

fn popup_visibility_command(visible: bool) -> SHOW_WINDOW_CMD {
    if visible {
        SW_SHOWNOACTIVATE
    } else {
        SW_HIDE
    }
}

/// 自动关闭定时器：单一常驻线程 + 消息驱动，取代原先「每次 show 起一个 8s 线程」的做法
/// （原实现每个工具条弹窗都 spawn 一个线程，频繁划词会堆积大量短命线程）。
/// show 时投递 `ArmMsg{generation,deadline}`；线程到点检查 SHOW_GEN 是否仍是该 generation，
/// 是则 hide（期间有新的 show 会发新 ArmMsg，旧消息的 generation 已失效，自然作废，不会误关新弹窗）。
static AUTO_CLOSE_TX: Mutex<Option<Sender<ArmMsg>>> = Mutex::new(None);

struct ArmMsg {
    generation: u64,
    deadline: Instant,
    ticket: Option<u64>,
}
fn queue_auto_close(app: &AppHandle, generation: u64, ticket: Option<u64>) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if SHOW_GEN.load(Ordering::SeqCst) != generation {
            return;
        }
        if let Ok(mut state) = PENDING_SESSION.lock() {
            if state.ticket().is_some() && state.ticket() != ticket {
                return;
            }
            if let Some(ticket) = ticket {
                state.clear_if(ticket);
            }
        }
        hide(&handle);
    });
}
pub(crate) fn dismiss_generation(app: &AppHandle, generation: u64) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if crate::selection_runtime::generation() == generation {
            dismiss(&handle);
        }
    });
}

/// 启动自动关闭常驻线程（在 ensure 首次创建 popup 时调用一次）。
fn start_auto_close(app: AppHandle) {
    let (tx, rx) = channel::<ArmMsg>();
    if let Ok(mut g) = AUTO_CLOSE_TX.lock() {
        *g = Some(tx);
    }
    std::thread::spawn(move || {
        let mut pending: Option<ArmMsg> = None;
        loop {
            if let Some(msg) = pending.take() {
                let now = Instant::now();
                if now >= msg.deadline {
                    queue_auto_close(&app, msg.generation, msg.ticket);
                    continue;
                }
                match rx.recv_timeout(msg.deadline - now) {
                    Ok(new) => pending = Some(new),
                    Err(RecvTimeoutError::Timeout) => pending = Some(msg),
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                // 首项 ArmMsg 不能丢：必须用 Ok(new) 收下，否则常驻线程会一直阻塞在 recv 上
                // 导致工具条永不自动关闭（原实现此处写成 `else if let Err(_) = rx.recv() { break }`，丢弃了首条消息）。
                match rx.recv() {
                    Ok(new) => pending = Some(new),
                    Err(_) => break,
                }
            }
        }
    });
}

/// 工具条当前是否可见。
pub fn popup_visible() -> bool {
    POPUP_VISIBLE.load(Ordering::SeqCst)
}

pub(crate) fn matches_popup_root(root: isize) -> bool {
    root != 0 && root == POPUP_HWND.load(Ordering::Acquire)
}

pub(crate) fn record_action_click(
    visible: bool,
    inside: bool,
    own: bool,
    root_matches: bool,
    armed: bool,
) {
    let flags = (visible as u64)
        | ((inside as u64) << 1)
        | ((own as u64) << 2)
        | ((root_matches as u64) << 3)
        | ((armed as u64) << 4);
    LAST_ACTION_CLICK.store(
        (crate::selection_runtime::now_ms() << 8) | flags | (1 << 7),
        Ordering::Release,
    );
}

fn action_click_summary() -> String {
    let packed = LAST_ACTION_CLICK.load(Ordering::Acquire);
    if packed == 0 || packed & (1 << 7) == 0 {
        return "none".into();
    }
    let at = packed >> 8;
    let age = crate::selection_runtime::now_ms().saturating_sub(at);
    if age > 2_000 {
        return "stale".into();
    }
    let flags = packed as u8;
    format!(
        "visible={},inside={},own={},root_match={},armed={},age_ms={age}",
        flags & 1 != 0,
        flags & 2 != 0,
        flags & 4 != 0,
        flags & 8 != 0,
        flags & 16 != 0,
    )
}

/// 判断某屏幕坐标（物理像素）是否落在工具条内。不可见时返回 false。
pub fn point_in_popup(x: i32, y: i32) -> bool {
    if !POPUP_VISIBLE.load(Ordering::SeqCst) {
        return false;
    }
    POPUP_RECT
        .lock()
        .ok()
        .and_then(|g| *g)
        .map(|(l, t, r, b)| x >= l && x <= r && y >= t && y <= b)
        .unwrap_or(false)
}

/// setup 内调用：常驻创建一次（`visible=false`）。
pub fn ensure(app: &AppHandle) -> Option<WebviewWindow> {
    if let Some(w) = app.get_webview_window(POPUP_LABEL) {
        return Some(w);
    }
    let page_app = app.clone();
    match crate::isolation::webview_builder(
        app,
        POPUP_LABEL,
        WebviewUrl::App("poc/popup.html".into()),
    )
    .title("DeepSeek 划词工具条")
    .inner_size(POPUP_DEFAULT_W, POPUP_LOGICAL_H)
    .decorations(false)
    .transparent(true)
    .always_on_top(true)
    .skip_taskbar(true)
    // 不给 resize 子窗口类任何机会：undecorated + resizable 正是 panel 上
    // 那个 TAURI_DRAG_RESIZE_* 子窗口类（Error 1411/1412）的成因。
    .resizable(false)
    .shadow(false)
    // 免打断工具条：显示时不抢走当前应用的焦点（否则用户刚划的选区会因失焦而丢）
    .focusable(false)
    .visible(false)
    .on_page_load(move |_, payload| match payload.event() {
        tauri::webview::PageLoadEvent::Started => {
            POPUP_PAGE
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .page_started();
        }
        tauri::webview::PageLoadEvent::Finished => {
            let queued = POPUP_PAGE
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .page_finished();
            if queued.is_some() {
                let app = page_app.clone();
                let main = app.clone();
                if app
                    .run_on_main_thread(move || show_at_cursor(&main))
                    .is_err()
                {
                    crate::diag::warn("popup page-load callback could not resume pending show");
                }
            }
        }
    })
    .build()
    {
        Ok(w) => {
            crate::diag::log(&format!(
                "popup 窗口创建成功（常驻，visible=false，初始宽={} h={}）",
                POPUP_DEFAULT_W, POPUP_LOGICAL_H
            ));
            // 启动常驻自动关闭线程（线程复用：取代原先「每次弹窗起一个 8s 线程」的做法）
            if let Ok(hwnd) = w.hwnd() {
                POPUP_HWND.store(hwnd.0 as isize, Ordering::Release);
            }
            start_auto_close(app.clone());
            Some(w)
        }
        Err(e) => {
            crate::diag::error(&format!("popup 窗口创建失败: {e}"));
            None
        }
    }
}

/// 光标屏幕坐标（物理像素）。
pub fn cursor_pos() -> (i32, i32) {
    let mut p = windows::Win32::Foundation::POINT::default();
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p);
    }
    (p.x, p.y)
}

/// ★ 纯函数：把一个尺寸为 `size` 的浮窗放在 `prefer`（首选左上角，物理像素）。
///
/// 越界时**单轴翻转**：右越界 → 翻到锚点左侧；下越界 → 翻到锚点上方；最后夹取到工作区
/// （工作区比窗口还小时以工作区左上角为准，保证不会跑到屏幕外）。
///
/// 抽成**共享纯函数**供工具条（[`show_at_cursor`]）与结果卡（`result::show`）复用：
/// 两处的翻边规则必须逐字一致，否则同一块屏幕边缘上两窗行为会分叉（设计文档 §5.2 明确
/// 要求「不复制粘贴」）。无 Tauri 依赖 ⇒ 四边与极窄工作区都可单测。
///
/// 参数：`prefer=(首选左上角)`、`anchor=(锚点矩形 x,y,w,h)`、`size=(窗宽,窗高)`、
/// `work=(工作区 x,y,w,h)`、`gap=与锚点的间隙`。全部为**物理像素**。
pub fn place_near(
    prefer: (i32, i32),
    anchor: (i32, i32, i32, i32),
    size: (i32, i32),
    work: (i32, i32, i32, i32),
    gap: i32,
) -> (i32, i32) {
    let (px, py) = prefer;
    let (ax, ay, _, _) = anchor;
    let (w, h) = size;
    let (wx, wy, ww, wh) = work;
    let mut x = px;
    let mut y = py;
    // 右边放不下 → 翻到锚点左侧；下边放不下 → 翻到锚点上方。
    if x + w > wx + ww {
        x = ax - w - gap;
    }
    if y + h > wy + wh {
        y = ay - h - gap;
    }
    // 极端情况（窗口比工作区还大）也要保证可见。
    x = x.clamp(wx, (wx + ww - w).max(wx));
    y = y.clamp(wy, (wy + wh - h).max(wy));
    (x, y)
}

/// 按文字估算按钮宽度（逻辑像素）。13px 字体：CJK ≈13px/字，ASCII ≈7.5px/字；
/// 按钮 = 左右 padding 8 + 图标 14 + 间距 4 + 文字。
fn text_px(s: &str) -> f64 {
    s.chars()
        .map(|c| if c.is_ascii() { 7.5 } else { 13.0 })
        .sum()
}
fn button_px(label: &str) -> f64 {
    26.0 + text_px(label) // 内边距 8(4×2) + 图标 14 + 图标/文字间距 4
}
/// 「复制」「⋯」按钮的固定宽度。
const COPY_PX: f64 = 52.0;
const MORE_PX: f64 = 26.0;
/// .bar 左右内边距合计 8px（4×2），按钮间距 2px，安全余量 8px。
const BAR_PAD: f64 = 8.0;
const BTN_GAP: f64 = 2.0;
const WIDTH_MARGIN: f64 = 8.0;

/// 工具条总宽：显示的固定动作 + **首行提示词** + ⋯。溢出项并入「⋮ 更多」浮层，不参与宽度估算，
/// 因此首行宽度稳定（不会随自定义数量增长）。clamp 到 [MIN_W, MAX_W]。
fn toolbar_width(labels: impl Iterator<Item = String>, copy: bool, favorite: bool) -> f64 {
    let mut w = BAR_PAD;
    let mut n = 0.0;
    if copy {
        w += COPY_PX;
        n += 1.0;
    }
    if favorite {
        w += button_px("收藏");
        n += 1.0;
    }
    for label in labels {
        w += button_px(&label);
        n += 1.0;
    }
    w += MORE_PX;
    n += 1.0; // ⋯ 按钮
    w += BTN_GAP * (n - 1.0);
    (w + WIDTH_MARGIN).clamp(MIN_W, MAX_W)
}

/// 在前端确认当前票据已安装后显示工具条，避免首击落在旧票据或空票据上。
pub fn show_at_cursor(app: &AppHandle) {
    let Some(win) = ensure(app) else {
        clear_pending_text();
        return;
    };

    let Some(ticket) = pending_ticket() else {
        cancel_pending_show();
        return;
    };

    let prompts = crate::prompts::load(app);
    let visible: Vec<_> = prompts.into_iter().filter(|p| !p.hidden).collect();
    let list_json = serde_json::to_string(&visible).unwrap_or_else(|_| "[]".into());
    let config = crate::config::load();
    let preferences = serde_json::json!({
        "toolbar_copy_visible": config.toolbar_copy_visible,
        "toolbar_favorite_visible": config.toolbar_favorite_visible,
    });
    let (page_step, layout) = {
        let mut page = POPUP_PAGE.lock().unwrap_or_else(|p| p.into_inner());
        let step = page.request(ticket);
        let mut layout = PREPARED_TOOLBAR.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(step, crate::selection::PopupPageStep::Prepare) {
            *layout = Some((
                ticket,
                toolbar_width(
                    visible.iter().take(INLINE_MAX).map(|p| p.label.clone()),
                    config.toolbar_copy_visible,
                    config.toolbar_favorite_visible,
                ),
                visible.len().min(INLINE_MAX)
                    + 1
                    + usize::from(config.toolbar_copy_visible)
                    + usize::from(config.toolbar_favorite_visible),
            ));
        }
        (step, layout.filter(|(prepared, _, _)| *prepared == ticket))
    };
    match page_step {
        crate::selection::PopupPageStep::Wait => return,
        crate::selection::PopupPageStep::Prepare => {
            let _ = win
                .eval(format!(
                    "if(window.__dsfPrepareSelection)window.__dsfPrepareSelection({},{},{});",
                    serde_json::json!(ticket),
                    list_json,
                    preferences
                ))
                .map_err(|e| {
                    POPUP_PAGE
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .preparation_failed(ticket);
                    crate::diag::warn(&format!("popup frontend preparation failed: {e}"));
                });
            return;
        }
        crate::selection::PopupPageStep::Show => {}
    }

    let _ = win.eval(format!(
        "window.__dsfSelectionTrace={};",
        crate::selection_trace::enabled()
    ));

    // 使用前端已确认的同一布局，避免准备期间保存设置造成宽度与按钮不符。
    let Some((_, logical_w, button_count)) = layout else {
        return;
    };
    let logical_h = POPUP_LOGICAL_H;
    if let Err(e) = win.set_size(LogicalSize::new(logical_w, logical_h)) {
        crate::diag::log(&format!(
            "popup set_size({logical_w},{logical_h}) 失败: {e}"
        ));
    }

    let (cx, cy) = cursor_pos();
    let monitor = app.monitor_from_point(cx as f64, cy as f64).ok().flatten();
    let scale = monitor.as_ref().map(|m| m.scale_factor()).unwrap_or(1.0);
    let w = (logical_w * scale).round() as i32;
    let h = (logical_h * scale).round() as i32;
    let gap = (CURSOR_GAP * scale).round() as i32;

    // 首选光标右下方；越界则单轴翻转，最后夹取到工作区。
    // ★ 与结果卡共用 `place_near`（同一纯函数）—— 光标点即「宽高为 0 的锚点矩形」，
    //   故这里的行为与抽取前的内联实现**逐字等价**（含 clamp 口径）。
    let (x, y) = match monitor.as_ref() {
        Some(m) => {
            let area = m.work_area();
            let work = (
                area.position.x,
                area.position.y,
                area.size.width as i32,
                area.size.height as i32,
            );
            // 存下布局现场，供「⋮ 更多」扩高时复用锚点/工作区/scale 重新定位（翻边）。
            if let Ok(mut g) = SHOW_LAST.lock() {
                *g = Some(LastShow {
                    anchor: (cx, cy),
                    scale,
                    work,
                    logical_w,
                });
            }
            place_near((cx + gap, cy + gap), (cx, cy, 0, 0), (w, h), work, gap)
        }
        // 取不到显示器信息：保持原行为（不 clamp）。
        None => (cx + gap, cy + gap),
    };

    let _ = win.set_position(PhysicalPosition::new(x, y));
    // Register the exact show before Tauri/WebView2 can emit foreground events.
    let popup = native_identity(POPUP_HWND.load(Ordering::Acquire))
        .filter(|t| t.pid == unsafe { windows::Win32::System::Threading::GetCurrentProcessId() });
    let serial = SHOW_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let show = PENDING_SESSION.lock().ok().and_then(|mut state| {
        if !source_alive(&state) || state.target() != crate::selection_runtime::target() {
            return None;
        }
        state.begin_show(
            serial,
            popup?,
            crate::selection_runtime::generation(),
            crate::selection_runtime::now_ms(),
        )
    });
    let Some(show) = show else {
        crate::diag::log("popup show-rejected stage=before-show");
        dismiss(app);
        return;
    };
    POPUP_VISIBLE.store(true, Ordering::SeqCst);
    crate::selection_trace::event("show-begin", Some(show.ticket), "bound");
    let Ok(hwnd) = win.hwnd() else {
        crate::diag::warn("popup show 失败: 无法取得原生窗口");
        dismiss(app);
        return;
    };
    // Tao's show() can briefly activate this window and invalidate the selection.
    // Pair native show/hide because Tao caches the VISIBLE flag as false.
    unsafe {
        let _ = ShowWindow(hwnd, popup_visibility_command(true));
    }
    let retained = PENDING_SESSION.lock().ok().is_some_and(|mut state| {
        state.retains(
            crate::selection_runtime::target(),
            popup_is_foreground(),
            source_alive(&state),
            crate::selection_runtime::generation(),
            crate::selection_runtime::now_ms(),
        ) && state.mark_popup_shown(show)
    });
    if !retained {
        crate::diag::log(&format!(
            "popup show-rejected stage=after-show ticket={} show_generation={} current_generation={} source_foreground={} popup_foreground={} source_alive={}",
            show.ticket,
            show.generation,
            crate::selection_runtime::generation(),
            crate::selection_runtime::target() == Some(show.source),
            popup_is_foreground(),
            crate::selection_runtime::is_native_target(show.source)
        ));
        dismiss(app);
        return;
    }
    return_show_focus(show);
    // Deferred work is executed on the main thread and revalidates the full lease.
    // Pointer-down ends the lease: a user's toolbar click must never lose focus to this work.
    let handle = app.clone();
    std::thread::spawn(move || {
        for last in [false, true] {
            std::thread::sleep(Duration::from_millis(150));
            let _ = handle.run_on_main_thread(move || {
                return_show_focus(show);
                if last {
                    if let Ok(mut state) = PENDING_SESSION.lock() {
                        state.finish_show(show);
                    }
                }
            });
        }
    });
    // 记录可见状态与屏幕矩形，供 mousehook 判定「点击在工具条外 → 自动隐藏」
    if let Ok(mut g) = POPUP_RECT.lock() {
        *g = Some((x, y, x + w, y + h));
    }
    POPUP_VISIBLE.store(true, Ordering::SeqCst);
    crate::diag::log(&format!(
        "popup 已 show（宽 {} 逻辑像素，首行 {} 个按钮，位于 ({x},{y}) scale={scale}）",
        logical_w, button_count
    ));
    arm_auto_close(app, POPUP_TIMEOUT_MS);
}

fn more_height(expanded: bool, overflow: usize) -> f64 {
    if !expanded {
        return POPUP_LOGICAL_H;
    }
    let n = overflow.min(FLY_MAX_ROWS);
    POPUP_LOGICAL_H + 12.0 + (n as f64 + 1.0) * FLY_ROW_H + if n > 0 { 9.0 } else { 0.0 }
}

/// 「⋮ 更多」：就地展开或收起浮层，并按新高度同步窗口位置和鼠标命中区域。
///
/// 不关闭、不消费待发文本 —— 用户点完浮层里的某项（或点“设置”）才真正关（走 on_action）。
/// 复用 show 时存下的锚点/工作区/scale，扩高后用 `place_near` 对新高度重新夹取（防止顶出屏幕）。
fn set_more_expanded(app: &AppHandle, expanded: bool) {
    let Some(win) = app.get_webview_window(POPUP_LABEL) else {
        return;
    };
    let Some(last) = SHOW_LAST.lock().ok().and_then(|g| (*g).clone()) else {
        crate::diag::warn("popup: open-more 但缺少 show 布局现场，忽略");
        return;
    };
    let list = crate::prompts::load(app);
    let labels: Vec<String> = list
        .iter()
        .filter(|p| !p.hidden)
        .map(|p| p.label.clone())
        .collect();
    // ★ 顶栏保留：窗口宽 = 顶栏宽；高度 = 顶栏 34 + 右下窄下拉（窄宽由 CSS 的 max-content 决定）。
    let new_h = more_height(expanded, labels.len().saturating_sub(INLINE_MAX));
    if let Err(e) = win.set_size(LogicalSize::new(last.logical_w, new_h)) {
        crate::diag::log(&format!(
            "popup 更多菜单 set_size({}, {new_h:.0}) 失败: {e}",
            last.logical_w
        ));
        return;
    }
    let gap = (CURSOR_GAP * last.scale).round() as i32;
    let w = (last.logical_w * last.scale).round() as i32;
    let h = (new_h * last.scale).round() as i32;
    let (cx, cy) = last.anchor;
    let (x, y) = place_near((cx + gap, cy + gap), (cx, cy, 0, 0), (w, h), last.work, gap);
    let _ = win.set_position(PhysicalPosition::new(x, y));
    if let Ok(mut g) = POPUP_RECT.lock() {
        *g = Some((x, y, x + w, y + h));
    }
    POPUP_VISIBLE.store(true, Ordering::SeqCst);
    let script = if expanded {
        "if (window.__dsfShowMore) window.__dsfShowMore();"
    } else {
        "if (window.__dsfHideMore) window.__dsfHideMore();"
    };
    let _ = win.eval(script);
    crate::diag::log(&format!(
        "popup 更多菜单 expanded={expanded}（宽 {} 高 {new_h:.0} 逻辑像素，{} 项进下拉，位于 ({x},{y})）",
        last.logical_w,
        labels.len().saturating_sub(INLINE_MAX)
    ));
}

/// 复用常驻自动关闭线程（start_auto_close 在 ensure 内启动一次）：
/// 通过 AUTO_CLOSE_TX 投递 ArmMsg{generation, deadline} 取代「每次弹窗起一个线程」，
/// 避免频繁划词堆积大量短命线程（线程复用）。常驻线程到点再按 SHOW_GEN 判定是否仍有效。
fn arm_auto_close(app: &AppHandle, timeout_ms: u64) {
    let generation = SHOW_GEN.load(Ordering::SeqCst);
    let ticket = PENDING_SESSION.lock().ok().and_then(|s| s.ticket());
    let msg = ArmMsg {
        generation,
        deadline: Instant::now() + Duration::from_millis(timeout_ms),
        ticket,
    };
    // 常驻线程未就绪（极端竞态：ensure 尚未调用 start_auto_close）时降级为一次性线程兜底，
    // 保证 8s 超时仍生效，不会因重构引入「永不关闭」的回归。
    let sent = AUTO_CLOSE_TX
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|tx| tx.send(msg).is_ok()))
        .unwrap_or(false);
    if !sent {
        let app = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(timeout_ms));
            queue_auto_close(&app, generation, ticket);
        });
    }
}

/// 关闭工具条：让在途超时失效 + 清可见标记 + hide。
///
/// ★ 修「首次点悬浮球，球背后透出划词工具条（白底「复制 … ⋮」）」：工具条同为
///   `transparent + always_on_top` 窗，`hide()` 只置 `WS_HIDE`，其合成表面回收有滞后 ——
///   透明球会读到工具条的**陈旧合成帧**（Click-through 的观感）。与 `hide_panel` 同机制：
///   hide 后强制球重绘一次，冲刷残留旧帧。这正是「**第二次点击就不出现**」里 `hide_panel`
///   已验证有效的那一步 —— 此前**只**加在 panel 侧，工具条侧缺失。
pub fn hide(app: &AppHandle) {
    crate::selection_runtime::invalidate();
    dismiss(app);
}

/// Mouse-down already invalidated the previous generation. Do not invalidate its later mouse-up.
pub fn dismiss(app: &AppHandle) {
    clear_pending_text();
    cancel_pending_show();
    SHOW_GEN.fetch_add(1, Ordering::SeqCst);
    POPUP_VISIBLE.store(false, Ordering::SeqCst);
    if let Some(w) = app.get_webview_window(POPUP_LABEL) {
        if let Ok(hwnd) = w.hwnd() {
            unsafe {
                let _ = ShowWindow(hwnd, popup_visibility_command(false));
            }
        }
    }
    // 冲刷残留在透明球表面的工具条旧帧（消「悬浮球背景渗出工具条」）。
    crate::flush_ball(app);
    crate::diag::log("popup 已 hide 并冲刷球合成表面");
}

pub fn accept_session(app: &AppHandle, session: crate::selection::Session) {
    crate::selection_trace::session("session-created", &session);
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || accept_session_on_main(&handle, session));
}
fn accept_session_on_main(app: &AppHandle, session: crate::selection::Session) {
    if !crate::selection_runtime::valid(&session.request)
        || !session.usable(
            crate::selection_runtime::target(),
            crate::selection_runtime::generation(),
            crate::selection_runtime::now_ms(),
        )
        || session.normalized.chars().count() < capture::MIN_CHARS
    {
        return;
    }
    crate::settings::clear_selection(app);
    crate::selection_trace::session("session-offer", &session);
    crate::diag::log(&format!(
        "selection status=SESSION_READY method={:?}",
        session.method
    ));
    if let Ok(mut pending) = PENDING_SESSION.lock() {
        pending.offer(session);
    }
    show_at_cursor(app);
}
fn popup_is_foreground() -> bool {
    let hwnd = POPUP_HWND.load(Ordering::Acquire);
    native_identity(hwnd).is_some_and(|t| {
        t.pid == unsafe { windows::Win32::System::Threading::GetCurrentProcessId() }
    }) && unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow().0 as isize == hwnd
    }
}
fn source_alive(state: &crate::selection::ToolbarSelection) -> bool {
    state
        .target()
        .is_some_and(crate::selection_runtime::is_native_target)
}
/// Called only by the native mouse hook on a verified popup hit. No I/O or UIA calls.
pub(crate) fn arm_action(root: isize) -> bool {
    if !matches_popup_root(root) || !popup_visible() {
        return false;
    }
    if let Ok(mut state) = PENDING_SESSION.lock() {
        let alive = source_alive(&state);
        return state.arm_verified_popup_click(
            alive,
            crate::selection_runtime::generation(),
            crate::selection_runtime::now_ms(),
        );
    }
    false
}
pub(crate) fn pending_ticket() -> Option<u64> {
    PENDING_SESSION.lock().ok().and_then(|s| s.ticket())
}
pub(crate) fn frontend_prepared(ticket: u64) -> bool {
    let current = pending_ticket();
    POPUP_PAGE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .acknowledge(ticket, current)
}
fn cancel_pending_show() {
    POPUP_PAGE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .cancel();
}
fn native_identity(hwnd: isize) -> Option<crate::selection::Target> {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow};
    unsafe {
        let h = HWND(hwnd as *mut _);
        if !IsWindow(Some(h)).as_bool() {
            return None;
        }
        let mut pid = 0;
        let thread = GetWindowThreadProcessId(h, Some(&mut pid));
        (pid != 0 && thread != 0).then_some(crate::selection::Target { hwnd, pid, thread })
    }
}
fn return_show_focus(show: crate::selection::PopupShow) {
    let generation = crate::selection_runtime::generation();
    let now = crate::selection_runtime::now_ms();
    let foreground =
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow().0 as isize };
    let allowed = SHOW_GEN.load(Ordering::SeqCst) == show.serial
        && popup_visible()
        && native_identity(show.popup.hwnd) == Some(show.popup)
        && PENDING_SESSION.lock().ok().is_some_and(|state| {
            state.can_return_focus(
                show,
                native_identity(foreground),
                source_alive(&state),
                generation,
                now,
            )
        });
    if allowed
        && crate::selection_runtime::generation() == generation
        && unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow().0 as isize }
            == show.popup.hwnd
    {
        // No state mutex across an API capable of generating a reentrant WinEvent.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(HWND(
                show.source.hwnd as *mut _,
            ));
        }
    }
}
/// WinEvent callback: bounded native identity checks only; no formatting, I/O or COM.
/// A stale/unrelated event is conservatively rejected, never a process-wide focus grant.
pub(crate) fn preserves_foreground(hwnd: isize) -> (bool, Option<u64>, Option<u64>, bool, isize) {
    let fg = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow().0 as isize };
    let Ok(state) = PENDING_SESSION.try_lock() else {
        return (false, None, None, false, fg);
    };
    let generation = crate::selection_runtime::generation();
    let now = crate::selection_runtime::now_ms();
    if fg != hwnd {
        // Keep the synthetic ticket observation even for a rejected queued event.
        // This does not relax the conservative foreground decision.
        return (
            false,
            state.ticket(),
            state.current_show(generation, now).map(|s| s.serial),
            source_alive(&state),
            fg,
        );
    }
    let popup = hwnd == POPUP_HWND.load(Ordering::Acquire);
    let identity = native_identity(hwnd);
    let verified_popup = popup
        && identity.is_some_and(|t| {
            t.pid == unsafe { windows::Win32::System::Threading::GetCurrentProcessId() }
                && state
                    .current_show(generation, now)
                    .map_or(true, |show| show.popup == t)
        });
    let alive = source_alive(&state);
    let preserved = alive
        && state.retains(
            identity.filter(|_| !popup),
            verified_popup && state.allows_popup_focus(generation, now),
            true,
            generation,
            now,
        );
    (
        preserved,
        state.ticket(),
        state.current_show(generation, now).map(|s| s.serial),
        alive,
        fg,
    )
}
fn take_pending_action(ticket: u64, consume: bool) -> Option<crate::selection::ToolbarAction> {
    let Ok(mut state) = PENDING_SESSION.lock() else {
        crate::diag::warn("[selection-action] rejected reason=session-lock-poisoned");
        return None;
    };
    let alive = source_alive(&state);
    let fg = crate::selection_runtime::target();
    let popup = popup_is_foreground();
    let generation = crate::selection_runtime::generation();
    let now = crate::selection_runtime::now_ms();
    let rejection = state.action_rejection(ticket, fg, popup, alive, generation, now);
    let result = state.take_action(ticket, fg, popup, alive, generation, now, consume);
    drop(state); // Never hold a hook-visible mutex during diagnostic file I/O.
    if let Some(action) = &result {
        crate::selection_trace::session("ticket-action", action.session());
    } else {
        let reason = if rejection == "accepted" {
            "state-changed"
        } else {
            rejection
        };
        crate::diag::warn(&format!(
            "[selection-action] rejected reason={reason} click={}",
            action_click_summary()
        ));
    }
    crate::selection_trace::event("ticket-check", Some(ticket), rejection);
    result
}
pub(crate) fn clear_pending_text() {
    let ticket = if let Ok(mut pending) = PENDING_SESSION.lock() {
        let ticket = pending.ticket();
        pending.clear();
        ticket
    } else {
        None
    };
    crate::selection_trace::event("popup-clear", ticket, "cleared");
}

/// 检查光标当前是否落在本应用**自己的某个窗口**内（settings / result / panel / popup / ball …）。
///
/// ★ 2026-09-19 修「设置页输入框划词后 Backspace 失效」：用户在**本应用自己的输入框**里
///   拖选（如设置页「面板网址」）时，Selection 也会被鼠标钩子触发 → 弹起工具条。此时无论
///   工具条是否抢焦点，都会干扰正在编辑的输入框。故**本应用窗口内的划词一律不弹工具条**，
///   （用户在自己的设置/面板里改文本是真编辑，不是「划词查询」，弹条既无意义又可能抢焦点）。
///
/// 用 `WindowFromPoint` 取光标处最顶层窗口，再沿祖先链（GetAncestor GA_ROOT）看是否等于
/// 本应用任一窗口的 HWND。纯 Win32，可在鼠标钩子的 worker 线程调用。
fn cursor_in_own_window(app: &AppHandle) -> bool {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, WindowFromPoint, GA_ROOT};
    let (cx, cy) = cursor_pos();
    let hwnd = unsafe { WindowFromPoint(POINT { x: cx, y: cy }) };
    if hwnd.is_invalid() {
        return false;
    }
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    for win in app.webview_windows().values() {
        if let Ok(h2) = win.hwnd() {
            if root.0 == h2.0 {
                return true;
            }
        }
    }
    false
}

/// 划词抓取的唯一入口（由全局鼠标钩子的 Selection 事件触发）：
/// 抓当前选区 → 成功则弹工具条；失败只落诊断日志（用户已要求不要浮层提示）。
///
/// 仅投递有界请求，不等待 UIA 或剪贴板；失败不弹提示。
pub fn trigger_selection(app: &AppHandle, request: crate::selection::Request) {
    dismiss(app);
    if cursor_in_own_window(app) {
        hide(app);
        return;
    }
    crate::selection_runtime::submit(app, request);
}

/// UIA 始终先于获准的回退；关闭回退时不调用任何自动复制 API。
#[cfg(test)]
fn selection_with_policy(
    use_uia: bool,
    allow_fallback: bool,
    uia: impl FnOnce() -> Option<String>,
    remember_raw: impl FnOnce(String),
    fallback: impl FnOnce() -> capture::CaptureOutcome,
) -> capture::CaptureOutcome {
    if use_uia {
        if let Some(raw) = uia() {
            let text = capture::normalize_text(&raw);
            if text.chars().count() >= capture::MIN_CHARS {
                remember_raw(raw);
                return capture::CaptureOutcome::Ok(
                    text.chars().take(capture::MAX_CHARS).collect(),
                );
            }
        }
    }
    if crate::release_policy::automatic_copy_allowed(allow_fallback) {
        fallback()
    } else {
        // 不将禁用回退误报为一次成功捕获。
        crate::diag::log("自动复制回退已关闭，UIA 未提供有效选区，跳过抓词");
        capture::CaptureOutcome::NoNewCopy
    }
}

/// 收藏只消费现有已校验选区，不执行复制或 AI 请求。
pub fn favorite_selection(app: &AppHandle, ticket: u64) -> Result<(), String> {
    let show_generation = SHOW_GEN.load(Ordering::SeqCst);
    let session = take_pending_action(ticket, true)
        .and_then(|a| {
            a.into_session(
                crate::selection_runtime::generation(),
                crate::selection_runtime::now_ms(),
            )
        })
        .ok_or("选区已失效，请重新划词后收藏")?;
    crate::favorites::save_selection(session.raw, "划词".into())?;
    crate::result::refresh_favorites(app);
    // Reuse the existing dismiss timer; a replacement selection advances SHOW_GEN.
    if let Ok(sender) = AUTO_CLOSE_TX.lock() {
        if let Some(sender) = sender.as_ref() {
            let _ = sender.send(ArmMsg {
                generation: show_generation,
                deadline: Instant::now() + Duration::from_millis(850),
                ticket: Some(ticket),
            });
        }
    }
    Ok(())
}

/// 工具条动作：复制、菜单或提示词；收藏由 IPC 分派至 favorite_selection。
pub fn on_action(app: &AppHandle, preset_name: &str, ticket: u64) {
    if preset_name == "close-more" {
        if take_pending_action(ticket, false).is_some() {
            set_more_expanded(app, false);
        }
        return;
    }
    if preset_name == "open-more" {
        // 「⋮ 更多」：若有溢出项才就地扩高展开浮层；无溢出则直接打开设置（避免空浮层「点了没东西」）。
        let overflow = {
            let list = crate::prompts::load(app);
            list.iter()
                .filter(|p| !p.hidden)
                .count()
                .saturating_sub(INLINE_MAX)
        };
        let selected = take_pending_action(ticket, overflow == 0);
        if overflow > 0 {
            if selected.is_some() {
                set_more_expanded(app, true);
            }
        } else if let Some(selected) = selected {
            crate::settings::open_from_selection(app, selected);
        }
        return;
    }

    if preset_name == "open-settings" {
        if let Some(selected) = take_pending_action(ticket, true) {
            crate::settings::open_from_selection(app, selected);
        }
        return;
    }

    // 常规动作：先关闭工具条，再消费选区文本
    let selected = take_pending_action(ticket, true).and_then(|a| {
        a.into_session(
            crate::selection_runtime::generation(),
            crate::selection_runtime::now_ms(),
        )
    });
    let Some(session) = selected else {
        crate::diag::warn("[M2] popup action 触发但待发文本已丢失");
        return; // A late action must not hide or revoke a replacement selection.
    };
    crate::selection_trace::session("action-text", &session);
    let (request, text) = (session.request, session.raw);
    hide(app);

    // 复制：写回系统剪贴板（不注入面板）
    if preset_name == "copy" {
        // Raw text and target identity were consumed from one verified session.
        crate::selection_trace::text("clipboard-write-input", &request, ticket, &text);
        if capture::set_clipboard_text(&text) {
            crate::selection_trace::text("clipboard-write-success", &request, ticket, &text);
            crate::diag::log("selection status=USER_COPY_SUCCESS");
        } else {
            crate::diag::log("selection status=USER_COPY_FAILED");
        }
        return;
    }

    // 其余都是提示词 id：内置 + 自定义统一，查列表拿指令
    let list = crate::prompts::load(app);
    let Some(p) = list.iter().find(|p| p.id == preset_name) else {
        crate::diag::warn(&format!("[M2] popup 收到未知 preset: {preset_name}"));
        return;
    };
    let prompt = crate::selection::compose(&p.instruction, &text);
    let anchor = crate::result::AnchorRect {
        x: request.point.0,
        y: request.point.1,
        w: 0,
        h: 0,
    };
    send_prompt(
        app,
        prompt,
        p.label.clone(),
        text,
        p.show_card,
        Some(anchor),
    );
}

/// 设置窗口里点「运行」某条提示词时调用（与 on_action 的提示词分支等价，走 settings-run 事件）。
pub fn run_prompt(app: &AppHandle, id: &str, text: String) {
    let list = crate::prompts::load(app);
    let Some(p) = list.iter().find(|p| p.id == id) else {
        crate::diag::warn(&format!("settings-run: 提示词不存在或已删除: {id}"));
        return;
    };
    let prompt = crate::selection::compose(&p.instruction, &text);
    let label = p.label.clone();
    let show_card = p.show_card;
    send_prompt(app, prompt, label.clone(), text, show_card, None);
    crate::diag::log(&format!(
        "settings-run: 已运行「{label}」（交付方式={}）",
        if show_card { "结果卡" } else { "面板" }
    ));
}

/// 共用的「发送」动作：硬约束空内容、**按提示词的交付方式分流**、注入。
///
/// ★ `show_card`（`Prompt::show_card`，设置页逐条可改）决定本条提示词走哪条路：
///   - `true`  = **显示结果卡片**：**不弹面板**（只保证远端页已加载），注入后起回读把回答搬上卡片；
///   - `false` = **弹出面板**：唤出面板并聚焦，注入后**不起回读**（用户自己在面板里看回答）。
///
/// ★ `label` / `quote` 只用于结果卡的 UI 文案（标题与引用原句），不参与任何判据。
fn send_prompt(
    app: &AppHandle,
    prompt: String,
    label: String,
    quote: String,
    show_card: bool,
    anchor: Option<crate::result::AnchorRect>,
) {
    if prompt.trim().is_empty() {
        crate::diag::warn("send_prompt: 待发送内容为空，已取消");
        return;
    }
    if !show_card {
        // ---- 交付方式 = 面板：弹出来让用户自己看，不起回读、不出卡片 ----
        let Some(panel) = crate::show_panel(app) else {
            crate::diag::warn("send_prompt: 面板窗口未创建（见 poc2-state.log）");
            return;
        };
        let _ = panel.show();
        if let Err(e) = panel.set_focus() {
            crate::diag::log(&format!(
                "send_prompt: 面板 set_focus 失败（注入可能因未聚焦而不发 Ctrl+V 兜底）: {e}"
            ));
        }
        inject::inject_and_send_async(panel, prompt);
        crate::diag::log(&format!(
            "send_prompt: 「{label}」已注入面板并唤起（交付方式=面板，不起回读）"
        ));
        return;
    }

    // ---- 交付方式 = 结果卡：**不弹面板**，只保证远端页已加载 ----
    let Some(panel) = crate::ensure_panel_loaded(app) else {
        crate::diag::warn("send_prompt: 面板窗口未创建（见 poc2-state.log）");
        return;
    };
    // ★ P1 修复（2026-09-25 审计）：结果卡路径此前只 `ensure_panel_loaded`（绝不 show/unminimize）。
    //   若面板处于**最小化**态，WebView2 渲染被节流、`__DSFLOAT__` 未就绪 → 注入 8 次耗尽 →
    //   静默放弃 + 超时交付**空结果卡**（用户实测「面板里明明回答了，卡片却空白」）。
    //   最小化 ≠ 隐藏（隐藏态 WebView2 仍渲染，见 `ensure_panel_loaded` 注释）；此处先恢复渲染。
    //   注：恢复后面板会短暂可见（罕见路径：用户把面板最小化后触发结果卡），属可接受权衡。
    if panel.is_minimized().unwrap_or(false) {
        let _ = panel.unminimize();
        crate::diag::log("send_prompt(结果卡): 面板此前最小化，已先 unminimize 以保注入成功");
    }
    let request = inject::inject_and_send_async(panel, prompt.clone());
    crate::diag::log(
        "send_prompt: **不弹面板**（交付方式=结果卡）；若日志随后出现「没找到输入框」，说明本轮尚未加载 DeepSeek，请先展开一次面板完成登录",
    );
    // ★ 结果卡闭环（R3）：**此前这条主链路根本没接回读** —— 只有托盘「诊断：发送并回读一轮」
    //   与卡片上的「继续提问」会 begin_watch，于是用户划词 → 点工具条 → 面板里回答了，
    //   却**永远等不到结果卡**。注入与回读必须成对出现，这才是完整链路。
    crate::readback::begin_watch(
        app,
        prompt,
        anchor,
        crate::readback::WatchOpts {
            request,
            tag: "popup".to_string(),
            source: format!("划词 · {label}"),
            title: format!("这里是我的{label}"),
            quote,
            ..Default::default()
        },
    );
}

/// Remove expired/changed-target raw text even if showing the window failed.
pub(crate) fn expire_session() {
    let mut expired = None;
    if let Ok(mut state) = PENDING_SESSION.lock() {
        let before = state.ticket();
        let alive = source_alive(&state);
        state.expire(
            crate::selection_runtime::target(),
            popup_is_foreground(),
            alive,
            crate::selection_runtime::generation(),
            crate::selection_runtime::now_ms(),
        );
        if state.ticket() != before {
            expired = before;
        }
    }
    if expired.is_some() {
        crate::selection_trace::event("popup-expire", expired, "revoked");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNOACTIVATE};

    #[test]
    fn toolbar_window_visibility_does_not_activate_the_source_application() {
        assert_eq!(popup_visibility_command(true), SW_SHOWNOACTIVATE);
        assert_eq!(popup_visibility_command(false), SW_HIDE);
    }

    #[test]
    fn closing_more_restores_toolbar_height_even_with_many_overflow_items() {
        assert_eq!(more_height(true, 2), 151.0);
        assert_eq!(more_height(true, 20), 343.0);
        for overflow in [0, 2, 20] {
            assert_eq!(more_height(false, overflow), 34.0);
        }
    }

    #[test]
    fn clipboard_fallback_policy_never_copies_without_opt_in() {
        for use_uia in [false, true] {
            for raw in [None, Some(String::new()), Some("x".into())] {
                let outcome = selection_with_policy(
                    use_uia,
                    false,
                    || raw,
                    |_| panic!("invalid UIA must not save raw text"),
                    || panic!("automatic copy must not run"),
                );
                assert!(matches!(outcome, capture::CaptureOutcome::NoNewCopy));
            }
        }
    }

    #[test]
    fn public_build_rejects_fallback_even_when_requested() {
        for uia in [false, true] {
            let outcome = selection_with_policy(
                uia,
                true,
                || None,
                |_| panic!("No UIA text"),
                || panic!("Public build must never invoke automatic clipboard capture"),
            );
            assert_eq!(outcome, capture::CaptureOutcome::NoNewCopy);
        }
    }

    #[test]
    fn clipboard_fallback_policy_keeps_uia_priority_and_raw_copy_content() {
        for allow in [false, true] {
            let raw = "第一行\n  第二行 😀";
            let mut saved = None;
            let outcome = selection_with_policy(
                true,
                allow,
                || Some(raw.into()),
                |text| saved = Some(text),
                || panic!("UIA already succeeded"),
            );
            assert!(
                matches!(outcome, capture::CaptureOutcome::Ok(text) if text == capture::normalize_text(raw))
            );
            assert_eq!(saved.as_deref(), Some(raw));
        }
    }

    #[test]
    fn clipboard_fallback_policy_never_runs_requested_fallback_in_public_build() {
        for use_uia in [false, true] {
            let calls = std::cell::Cell::new(0);
            let outcome = selection_with_policy(
                use_uia,
                true,
                || None,
                |_| panic!("missing UIA must not save raw text"),
                || {
                    calls.set(calls.get() + 1);
                    capture::CaptureOutcome::Ok("synthetic fallback".into())
                },
            );
            assert_eq!(outcome, capture::CaptureOutcome::NoNewCopy);
            assert_eq!(calls.get(), 0);
        }
    }

    /// 工作区 1920×1080 @ (0,0)。
    const WORK: (i32, i32, i32, i32) = (0, 0, 1920, 1080);

    #[test]
    fn place_near_keeps_prefer_when_room_available() {
        // 空间充裕 → 原样落在首选位置（工具条：光标右下）。
        let (x, y) = place_near((408, 308), (400, 300, 0, 0), (320, 42), WORK, 8);
        assert_eq!((x, y), (408, 308));
    }

    #[test]
    fn place_near_flips_left_at_right_edge() {
        // 锚点贴右边界 → 翻到锚点左侧。
        let (x, y) = place_near((1888, 100), (1880, 100, 0, 0), (320, 42), WORK, 8);
        assert_eq!(x, 1880 - 320 - 8);
        assert_eq!(y, 100);
    }

    #[test]
    fn place_near_flips_up_at_bottom_edge() {
        // 锚点贴下边界 → 翻到锚点上方。
        let (x, y) = place_near((100, 1078), (100, 1070, 0, 0), (320, 42), WORK, 8);
        assert_eq!(x, 100);
        assert_eq!(y, 1070 - 42 - 8);
    }

    #[test]
    fn place_near_rect_anchor_sits_below() {
        // 结果卡：锚点矩形**正下方**、左边缘对齐。
        let (x, y) = place_near((400, 408), (400, 300, 200, 100), (380, 260), WORK, 8);
        assert_eq!((x, y), (400, 408));
    }

    #[test]
    fn place_near_rect_anchor_flips_up_at_bottom() {
        // 选区贴近底部 → 卡片翻到选区上方。
        let (x, y) = place_near((400, 1088), (400, 1000, 200, 80), (380, 260), WORK, 8);
        assert_eq!(x, 400);
        assert_eq!(y, 1000 - 260 - 8);
    }

    #[test]
    fn place_near_clamps_when_work_area_narrower_than_window() {
        // 极端：窗口比工作区还大 → 夹到工作区左上角，不得为负。
        let work = (10, 20, 200, 150);
        let (x, y) = place_near((0, 0), (0, 0, 0, 0), (380, 260), work, 8);
        assert_eq!((x, y), (10, 20));
    }

    #[test]
    fn toolbar_width_estimation_is_clamped() {
        // 工具条宽度估算仍在 [MIN_W, MAX_W] 区间（回归：抽函数不应影响该口径）。
        assert_eq!(toolbar_width(std::iter::empty(), true, true), MIN_W);
        let many = (0..40).map(|i| format!("提示词{i}")).collect::<Vec<_>>();
        assert_eq!(toolbar_width(many.into_iter(), true, true), MAX_W);
    }

    #[test]
    fn toolbar_width_excludes_hidden_actions_but_keeps_menu_space() {
        let labels = || ["解释文字".into(), "面试回答".into(), "翻译选区".into()].into_iter();
        let both = toolbar_width(labels(), true, true);
        assert_eq!(
            both - toolbar_width(labels(), false, true),
            COPY_PX + BTN_GAP
        );
        assert_eq!(
            both - toolbar_width(labels(), true, false),
            button_px("收藏") + BTN_GAP
        );
        assert_eq!(
            both - toolbar_width(labels(), false, false),
            COPY_PX + button_px("收藏") + 2.0 * BTN_GAP
        );
        for copy in [false, true] {
            for favorite in [false, true] {
                assert_eq!(toolbar_width(std::iter::empty(), copy, favorite), MIN_W);
            }
        }
    }
}
