// src-tauri/src/services/file_windows.rs — 多窗口路由与窗口生命周期 (T30 / R-36).
//
// 责任 (D1/D3/D4/D7):
//   - route_open: OS 级打开 markdown 文件的统一入口 (macOS RunEvent::Opened /
//     Windows·Linux single-instance 回调转发的 argv 都走这里). 按
//     pending_open::decide_route_target / try_claim_cold_main 决定:
//       * 冷启动窗口期 (main 前端尚未 pull) → 写 main 的 pending + emit_to("main",
//         "kite://open-file"); 前端「先 listen 后 pull」的确定性链 (App.tsx T30) 接住.
//       * 热启动 → open_or_focus: 同 canonical 路径已有窗口 → focus (含 unminimize);
//         否则新建 doc-{n} 窗口.
//   - open_or_focus 同时用于 setup 钩子里冷启动多选 argv 的附加文件 (绕过冷启动 main
//     路由, 直接建文档窗口).
//   - 新建窗口参数复刻 tauri.conf.json 的 main 窗口 (1024x720 / resizable / 标题=文件名).
//     位置: 显式级联偏移 (见下方 CASCADE_STEP 注释) — 不设 position 时 tao 会把新窗
//     居中到与主窗完全相同的位置, 看起来像「没有新窗口」.
//     dragDropEnabled 在 Tauri 2 里默认开启 (WebviewBuilder 的 drag_drop_handler_enabled
//     默认 true; WebviewWindowBuilder 2.11.5 只暴露 disable_drag_drop_handler), 无需显式设置.
//   - 窗口销毁 (WindowEvent::Destroyed) → 清理 pending_open 的 pending 槽与 path 映射.
//
// 线程模型: 建窗必须在主线程.
//   - macOS RunEvent::Opened 与 setup 钩子都在主线程;
//   - Linux 的 single-instance 回调跑在 zbus 线程 (见 tauri-plugin-single-instance
//     platform_impl/linux.rs), Windows 的 WM_COPYDATA 回调在主线程;
//   因此统一经 AppHandle::run_on_main_thread 调度, 不依赖调用线程假设 (D7).
//
// 与 pending_open.rs 的分工: pending_open 是纯状态 (单测覆盖路由判定/label/去重/pending),
// 本模块只做 Tauri 侧副作用 (建窗/聚焦/事件/清理).

use std::path::{Path, PathBuf};

use tauri::{AppHandle, Emitter as _, Manager as _, WebviewUrl, WindowEvent};

use crate::pending_open::{PendingOpen, MAIN_WINDOW};

/// 事件名 — 与前端 App.tsx 的 tauriListen('kite://open-file') 一致.
/// payload 保持与 T26+ 相同的 string 路径 (D4).
pub const OPEN_FILE_EVENT: &str = "kite://open-file";

/// 新建窗口尺寸 — 复刻 tauri.conf.json app.windows[0] 的 main 窗口 (D7).
const WINDOW_WIDTH: f64 = 1024.0;
const WINDOW_HEIGHT: f64 = 720.0;

/// 级联偏移步长 (logical px) — 新 doc 窗口相对基准窗右下偏移, 避免与基准窗精确重叠.
/// 背景 (T30 窗口位置修复): tao 0.35.3 macOS window.rs:331-333 在未指定 position 时
/// 调用 ns_window.center() — 主窗与 doc 窗都是 1024x720 且都居中 → 新窗精确盖在旧窗
/// 正上方, 用户误以为「没有新窗口 / 旧窗被关闭」. 现在显式给新窗级联位置.
const CASCADE_STEP: f64 = 28.0;

/// 级联级数上限 — k = (已开 doc 窗数 % CASCADE_MAX_STEPS) + 1 ∈ [1, 7],
/// 取模防止窗口数增多时位置无限右下漂移.
const CASCADE_MAX_STEPS: usize = 7;

/// cascade_position — 纯函数: 由基准窗位置 + 工作区 + 新窗尺寸 + 级数 k 算新窗 logical 位置.
///   - base_logical: 基准窗左上角 (logical px).
///   - work_area_logical: Some(((x, y), (w, h))) 为基准窗所在显示器工作区 (logical);
///     None 表示拿不到显示器信息 → 只加偏移不钳制.
///   - win_size: 新窗 logical 尺寸.
///   - k: 级数 (>= 1).
/// 钳制规则: 保证新窗完整落在工作区内 (右/下越界 → 钳到边界); 若窗口比工作区还大,
/// 钳到工作区原点 (至少标题栏可见, 不出现负坐标漂移).
fn cascade_position(
    base_logical: (f64, f64),
    work_area_logical: Option<((f64, f64), (f64, f64))>,
    win_size: (f64, f64),
    k: usize,
) -> (f64, f64) {
    let offset = CASCADE_STEP * k as f64;
    let mut x = base_logical.0 + offset;
    let mut y = base_logical.1 + offset;
    if let Some(((wa_x, wa_y), (wa_w, wa_h))) = work_area_logical {
        let max_x = wa_x + wa_w - win_size.0;
        let max_y = wa_y + wa_h - win_size.1;
        // 先 min 再 max: 窗口大于工作区 (max < wa_x) 时结果落在 wa_x (工作区原点).
        x = x.min(max_x).max(wa_x);
        y = y.min(max_y).max(wa_y);
    }
    (x, y)
}

/// next_window_position — 为新 doc 窗口算级联位置 (logical).
/// 基准窗: 当前聚焦窗口优先 — 从「用户眼前的窗」级联 = 经典体感; 回退 main 窗口.
/// 注: Manager::get_focused_window 被 tauri `unstable` feature 闸控 (未启用, 不为当前位置
/// 计算启用 unstable API), 这里用公开的 webview_windows() + WebviewWindow::is_focused()
/// 等价取 (Tauri 内部 get_focused_window 的实现同此: find(is_focused)).
/// 两者都拿不到位置 → None (调用方不设 position, 维持系统居中回退).
fn next_window_position(app: &AppHandle, state: &PendingOpen) -> Option<(f64, f64)> {
    let k = (state.doc_window_count() % CASCADE_MAX_STEPS) + 1;
    let base = app
        .webview_windows()
        .into_values()
        .find(|w| w.is_focused().unwrap_or(false))
        .or_else(|| app.get_webview_window(MAIN_WINDOW))?;
    position_from_metrics(
        base.outer_position().ok(),
        base.scale_factor().ok(),
        base.current_monitor().ok().flatten(),
        k,
    )
}

/// 把 Tauri 的 Physical 度量 (基准窗位置/缩放/显示器工作区) 换算成 logical 后调 cascade_position.
/// 换算依据: outer_position 返回 Physical (webview_window.rs:1710), builder.position 接受
/// logical (webview_window.rs:799) → 必须除以 scale_factor, 不能直接混用.
fn position_from_metrics(
    outer: Option<tauri::PhysicalPosition<i32>>,
    scale: Option<f64>,
    monitor: Option<tauri::Monitor>,
    k: usize,
) -> Option<(f64, f64)> {
    let pos = outer?;
    let scale = match scale {
        Some(s) if s > 0.0 => s,
        _ => 1.0,
    };
    let base_logical = (pos.x as f64 / scale, pos.y as f64 / scale);
    let work_area_logical = monitor.map(|m| {
        let s = m.scale_factor();
        let wa = m.work_area();
        (
            (wa.position.x as f64 / s, wa.position.y as f64 / s),
            (wa.size.width as f64 / s, wa.size.height as f64 / s),
        )
    });
    Some(cascade_position(
        base_logical,
        work_area_logical,
        (WINDOW_WIDTH, WINDOW_HEIGHT),
        k,
    ))
}

/// route_open — OS 级打开一个 markdown 文件的统一入口.
///
/// 冷启动窗口期 (D3): main 前端还没 pull 过 → 写 main 的 pending + 只通知 main 窗口.
/// 热启动: 在主线程上 open_or_focus (同路径 focus / 新建 doc-{n}).
pub fn route_open(app: &AppHandle, path: PathBuf) {
    let Some(state) = app.try_state::<PendingOpen>() else {
        return;
    };
    // D1: 冷启动第一个文件路由到 main 窗口 (避免启动出现「空主页 + 文档窗」并排).
    // T30 修复: try_claim_cold_main 原子完成「判定 + 写入 + 消费冷槽」— 冷窗口期
    // 后续文件 claim 失败 → 走 NewOrFocus 新建窗口 (旧实现每个冷文件都 set_for(MAIN),
    // 后者覆盖前者: macOS 多选冷启动丢文件 / Windows argv 首文件被二次双击覆盖).
    // main 窗口不存在时不消费冷槽 (落到下面的新建窗口分支).
    if app.get_webview_window(MAIN_WINDOW).is_some() && state.try_claim_cold_main(path.clone()) {
        // D4: emit_to 只发给 main — 旧实现 app_handle.emit 是全局广播,
        // 多窗口下会让所有已开窗口都替换成这个文件. emit_to 线程安全, 可在任意线程调用.
        if let Err(e) = app.emit_to(
            MAIN_WINDOW,
            OPEN_FILE_EVENT,
            path.to_string_lossy().to_string(),
        ) {
            eprintln!("[file-windows] emit_to main failed: {e}");
        }
        return;
    }
    // 热启动: 建窗/聚焦必须在主线程 (single-instance 回调线程不保证).
    let app_for_main = app.clone();
    if let Err(e) = app.run_on_main_thread(move || {
        open_or_focus(&app_for_main, path);
    }) {
        eprintln!("[file-windows] run_on_main_thread failed: {e}");
    }
}

/// open_or_focus — 同 canonical 路径已有窗口 → focus; 否则新建 doc-{n} 窗口.
///
/// 必须在主线程调用 (WebviewWindowBuilder::build 要求).
/// 调用方: 热启动 route_open (经 run_on_main_thread) 与 main.rs setup (冷启动多选附加文件).
pub fn open_or_focus(app: &AppHandle, path: PathBuf) {
    let Some(state) = app.try_state::<PendingOpen>() else {
        return;
    };
    let key = canonical_key(&path);

    // 同路径去重: 已有窗口 → 聚焦 (含从最小化恢复), 不再开第二个.
    if let Some(label) = state.label_for_path(&key) {
        if let Some(win) = app.get_webview_window(&label) {
            let _ = win.unminimize();
            let _ = win.show();
            let _ = win.set_focus();
            return;
        }
        // 窗口已不在 (Destroyed 清理缺失时的兜底) → 去掉脏映射后继续新建.
        state.unbind_window(&label);
    }

    let label = state.alloc_label();
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "KITE".to_string());

    // 建窗前先写 pending: 新窗口前端起来后会立刻 pull 自己窗口的 pending,
    // 必须已有值, 否则它会走「无 pending → restore 上一次文件」(D2/D5).
    state.set_for(&label, path.clone());
    state.bind_path(&key, &label);

    let mut builder = tauri::webview::WebviewWindowBuilder::new(
        app,
        &label,
        WebviewUrl::App("index.html".into()),
    )
    .title(format!("{file_name} - KITE"))
    .inner_size(WINDOW_WIDTH, WINDOW_HEIGHT)
    .resizable(true);
    // T30 窗口位置修复: 显式级联位置 — 不设 position 时 tao 会把 1024x720 新窗
    // 居中到与主窗完全相同的位置 (精确覆盖, 看起来像「没有新窗口」).
    if let Some((x, y)) = next_window_position(app, &state) {
        builder = builder.position(x, y);
    }
    let built = builder.build();

    match built {
        Ok(window) => {
            // 窗口销毁 → 清理注册表 (pending 槽 + path 映射), 之后同文件再打开会新建窗口.
            let app_handle = app.clone();
            let label_for_event = label.clone();
            window.on_window_event(move |event| {
                if let WindowEvent::Destroyed = event {
                    if let Some(state) = app_handle.try_state::<PendingOpen>() {
                        state.unbind_window(&label_for_event);
                    }
                }
            });
        }
        Err(e) => {
            eprintln!("[file-windows] create window failed ({path:?}): {e}");
            state.unbind_window(&label);
        }
    }
}

/// canonical path 字符串键 — 去重表用. canonicalize 失败 (文件不存在等) 回退原始路径.
fn canonical_key(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- T30 窗口位置修复: cascade_position 纯函数 ----

    #[test]
    fn cascade_first_window_offsets_by_one_step() {
        // k=1: 基准窗右下 28px — 不再与基准窗精确重叠 (用户回归修复点).
        let (x, y) = cascade_position((100.0, 80.0), None, (1024.0, 720.0), 1);
        assert_eq!((x, y), (128.0, 108.0));
    }

    #[test]
    fn cascade_offset_grows_with_k() {
        let (x1, y1) = cascade_position((100.0, 80.0), None, (1024.0, 720.0), 2);
        let (x2, y2) = cascade_position((100.0, 80.0), None, (1024.0, 720.0), 5);
        assert_eq!((x1, y1), (156.0, 136.0));
        assert_eq!((x2, y2), (240.0, 220.0));
        assert!(x1 < x2 && y1 < y2, "offset must be monotonic in k");
    }

    #[test]
    fn cascade_clamps_to_work_area_right_and_bottom() {
        // 工作区 (0,0) 1440x900; 基准窗贴右下 + k=7 → 越界 → 钳到边界.
        let wa = Some(((0.0, 0.0), (1440.0, 900.0)));
        let (x, y) = cascade_position((400.0, 260.0), wa, (1024.0, 720.0), 7);
        // max_x = 1440-1024 = 416; max_y = 900-720 = 180.
        assert_eq!((x, y), (416.0, 180.0));
    }

    #[test]
    fn cascade_without_work_area_only_offsets() {
        // 拿不到 monitor → 不钳制, 只加偏移.
        let (x, y) = cascade_position((1000.0, 800.0), None, (1024.0, 720.0), 7);
        assert_eq!((x, y), (1000.0 + 28.0 * 7.0, 800.0 + 28.0 * 7.0));
    }

    #[test]
    fn cascade_window_larger_than_work_area_pins_to_origin() {
        // 窗口比工作区大: max < 工作区原点 → 回退到工作区原点 (标题栏可见, 不漂移出屏).
        let wa = Some(((10.0, 20.0), (800.0, 600.0)));
        let (x, y) = cascade_position((100.0, 100.0), wa, (1024.0, 720.0), 1);
        assert_eq!((x, y), (10.0, 20.0));
    }

    #[test]
    fn cascade_never_goes_below_work_area_origin() {
        // 基准窗在工作区原点以外 → 钳回工作区原点, 不留在工作区外.
        let wa = Some(((0.0, 0.0), (1440.0, 900.0)));
        let (x, y) = cascade_position((-300.0, -400.0), wa, (1024.0, 720.0), 1);
        assert_eq!((x, y), (0.0, 0.0));
    }
}
