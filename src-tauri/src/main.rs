// T06 阶段 main.rs: 注册 dialog / fs / shell / store 四个 Tauri 2 插件
// 并把 commands::read_markdown_file / load_preferences / save_preferences /
// set_window_title / get_recent_files / add_recent_file / clear_recent_files
// 七个命令加入 invoke_handler.
//
// T06 增量:
//   - manage(RecentState) 在 setup 钩子中注入;
//   - load_from_store 在 setup 钩子中调用一次 hydrate (NFR-05).
//   - 在 invoke_handler 中追加 get_recent_files / add_recent_file / clear_recent_files.
//
// T16-P2 增量:
//   - 在 invoke_handler 中追加 export_html (FR-01) + set_fullscreen (FR-03).
//
// T29 增量 (R-35):
//   - 在 invoke_handler 中追加 copy_file_to_clipboard (系统剪贴板写入文件路径).
//
// macOS 文件打开 (md/markdown) 增量:
//   - 启动时把 std::env::args() 中第一个 .md 路径作为 "启动文件", cache 到
//     tauri::State<PendingOpen>. 由 frontend 启动后通过 listen("kite://open-file")
//     主动 invoke 拉取, 拉完即清, 避免二次加载.
//   - .run() 闭包接管 RunEvent::Opened { urls } (macOS 应用已运行时被 Finder 重新
//     打开), 同样 cache + emit("kite://open-file"), 让前端实时加载.
//
// T30 (R-36) 多窗口 + 冷启动确定性链增量:
//   - OS 级打开 (冷启动 argv / macOS Opened / Windows·Linux single-instance 转发)
//     统一走 services::file_windows::route_open:
//       * 冷启动窗口期 (main 前端尚未 pull) → 写 main 的 per-window pending +
//         emit_to("main") (旧全局 emit 已被删除, 否则所有窗口都会替换成同一文件);
//       * 热启动 → 每文件新建 doc-{n} 窗口 / 同路径已有窗口 → focus.
//   - 冷启动 argv 不再 take(1): 全部 md 参数由 markdown_args 提取, 第一个路由到
//     main 窗口 pending, 其余在 setup 钩子逐个建文档窗口 (Windows 多选双击).
//   - Windows / Linux 注册 tauri-plugin-single-instance 作为**第一个** plugin:
//     第二次双击转发 argv 给运行中的实例并退出, 不再起第二个进程 (cfg 闸控).
//
// 注释:
// - 因为 main.rs 是独立二进制 (Cargo.toml `[[bin]]`), 通过 kite_lib::commands
//   引用 lib 模块, 不要绕过 kite_lib (避免双份代码).
// - 不启用 dangerousRemoteUrlIpcAccess / dangerousUseHttpScheme /
//   dangerousDisableAssetCspModifier (NFR-SEC-02).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use kite_lib::commands;
use kite_lib::pending_open::{
    is_markdown_path, markdown_args, split_cold_start_paths, PendingOpen,
};
use kite_lib::services::favorites as favorites_svc;
use kite_lib::services::file_windows;
use kite_lib::services::recent_dirs as recent_dirs_svc;
use kite_lib::services::recent_files as recent_svc;
// macOS / iOS / Android 专属: RunEvent::Opened 变体在这些平台才存在,
// 用 #[cfg] 隔离, 避免非这些平台出现 unused import 警告.
use tauri::Manager;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
use tauri::RunEvent;
// Windows / Linux 专属: single-instance 回调里把 argv 转成 PathBuf.
#[cfg(any(target_os = "windows", target_os = "linux"))]
use std::path::PathBuf;

fn main() {
    // T30 (R-36): 冷启动 argv 多文件 — markdown_args 提取全部 md 路径 (过滤 flag / 非 md),
    // 第一个写 main 窗口的 pending (D1: 避免启动出现空主页+文档窗并排),
    // 其余在 setup 钩子里逐个建文档窗口.
    // 顺带覆盖 Windows 冷启动双击 (shell 把文件路径传进 argv) 与 `open -a --args`.
    let (first_path, extra_paths) = split_cold_start_paths(markdown_args(std::env::args().skip(1)));
    let pending = PendingOpen::default();
    if let Some(first) = first_path {
        // T30 修复: 首文件占冷槽并置 cold_main_served — 冷窗口期内若又有 OS 级打开
        // (single-instance 转发 / macOS Opened), 不再覆盖 argv 首文件, 改走新建窗口.
        let _ = pending.try_claim_cold_main(first);
    }

    let builder = tauri::Builder::default();
    // T30 (R-36) D6: single-instance 必须最先注册 — 它要在其他插件/窗口初始化之前
    // 完成「是否已有实例」判定. Windows / Linux 热启动再次双击时, 第二个进程把 argv
    // 转发给运行中的实例后退出; 回调里复用同一 route_open (main 已 pull → 每文件新建窗口).
    // 注意日志: args 含 argv[0] (可执行文件), is_markdown_path 会自然过滤.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
        for arg in &args {
            if is_markdown_path(arg) {
                file_windows::route_open(app, PathBuf::from(arg));
            }
        }
    }));
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_store::Builder::default().build())
        .manage(pending)
        .setup(move |app| {
            // T06: 注入 RecentState 并 hydrate.
            app.manage(recent_svc::init_state());
            if let Err(e) = recent_svc::load_from_store(app.handle()) {
                eprintln!("[recent_files] hydrate failed: {e}");
            }

            // T25 (F-27): 注入 RecentDirsState 并 hydrate.
            // 独立 JSON 文件 app_data_dir/recent_dirs.json, 不与 F-03 共享.
            app.manage(recent_dirs_svc::init_state());
            if let Err(e) = recent_dirs_svc::load_from_store(app.handle()) {
                eprintln!("[recent_dirs] hydrate failed: {e}");
            }

            // 收藏 (favorites): 独立 JSON 文件 app_data_dir/favorites.json.
            // degraded 模式见 services/favorites.rs 模块头 — version 过新时保留原文件、拒绝变更.
            app.manage(favorites_svc::FavoritesState::new());
            if let Err(e) = favorites_svc::load_from_store(app.handle()) {
                eprintln!("[favorites] hydrate failed: {e}");
            }

            // T20+ (R-07 修复): dev 模式下运行时设置 Dock / Window 图标.
            // 背景: cargo tauri dev 运行的是裸二进制, macOS Dock 会读链接进二进制的默认
            // Rust/Tauri 图标, 完全忽略 tauri.conf.json::bundle.icon. cargo tauri build 才会
            // 把 bundle.icon 装进 KITE.app/Contents/Resources/. 显式调用 set_icon 让 dev 模式
            // 也立刻显示用户的 kite 图标, 不需要每次打包验证.
            //
            // 实现: 用 include_bytes! 把图标嵌入二进制, 运行时通过 tauri::image::Image::from_bytes
            // 加载. 优势: 与 cargo tauri build 行为一致, 任何 runtime cwd / 安装路径都不会
            // 找不到图标. 失败时 eprintln 但不 panic — 不阻塞 app 启动 (Windows / Linux 上
            // set_icon 是 no-op, macOS 上 dock icon 偶尔因缓存刷新慢需重启, 都不影响功能).
            if let Some(window) = app.get_webview_window("main") {
                let icon_bytes = include_bytes!("../icons/128x128.png");
                match tauri::image::Image::from_bytes(icon_bytes) {
                    Ok(icon) => {
                        if let Err(e) = window.set_icon(icon) {
                            eprintln!("[set_icon] failed: {e}");
                        }
                    }
                    Err(e) => eprintln!("[set_icon] decode failed: {e}"),
                }
            }

            // T30 (R-36): 冷启动多选 argv 的附加文件 → 逐个建文档窗口.
            // 绕过 route_open 的冷启动 main 路由 (附加文件要独立窗口, 不是覆盖 main).
            // setup 在主线程, 可直接建窗.
            for extra in extra_paths {
                file_windows::open_or_focus(app.handle(), extra);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::read_markdown_file,
            commands::path_exists,
            commands::load_preferences,
            commands::save_preferences,
            commands::set_window_title,
            commands::get_recent_files,
            commands::add_recent_file,
            commands::clear_recent_files,
            commands::open_external_url,
            commands::resolve_image_path,
            commands::load_progress,
            commands::save_progress,
            commands::list_dir,
            // T16-P2 (FR-01 / FR-03): 必须在这里注册, 否则 Tauri 找不到命令.
            // 用户曾经看到的 "Command set_fullscreen not found" 正是由于遗漏注册.
            commands::export_html,
            commands::set_fullscreen,
            // 文件打开: 前端启动后主动拉一次 (T30: 返回调用者窗口自己的 pending).
            commands::get_pending_open_file,
            // T24 (F-26): 在外部编辑器中打开当前文档.
            commands::open_in_external_editor,
            // T25 (F-27): 4 个最近目录 IPC 命令, 必须显式注册
            // (否则 Tauri 找不到, JS 端会收到 "Command X not found").
            commands::get_recent_dirs,
            commands::add_recent_dir,
            commands::remove_recent_dir,
            commands::clear_recent_dirs,
            // T26 (R-12 修复): 外部编辑器改回后刷新. focus 事件 + 手动按钮均走此.
            commands::get_file_fresh,
            // T29 (R-35): 拷贝文件到系统剪贴板 (NSPasteboard/CF_HDROP/text/uri-list).
            // 不能走 Web Clipboard API, Tauri WebView 沙箱限制下返回 NotAllowedError.
            commands::copy_file_to_clipboard,
            commands::copy_path_to_clipboard,
            // 收藏 (favorites) — 7 个 IPC 命令必须显式注册 (同 recent_dirs 约定).
            commands::get_favorites,
            commands::add_favorite,
            commands::remove_favorite,
            commands::create_favorite_folder,
            commands::rename_favorite_folder,
            commands::move_favorite_node,
            commands::delete_favorite_folder,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            // macOS / iOS / Android: 应用已运行时, Finder/Dock 重新打开会派发 Opened.
            // 注意: RunEvent::Opened 变体在 tauri 2.x 里有 #[cfg(target_os = ...)] 闸控,
            // Windows / Linux 上不存在; 用单独的可调用函数走 #[cfg] 隔离,
            // 避免对非 macOS 目标引入编译错误.
            #[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
            if let RunEvent::Opened { urls } = &event {
                on_opened(app_handle, urls);
            }

            // 非 Apple/Android 平台: 热启动的二次双击由 single-instance 插件转发 argv
            // (见 builder 链首位), 不经过 RunEvent::Opened.
            #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
            {
                let _ = (app_handle, &event);
            }
        });
}

/// 处理 macOS / iOS / Android 的 RunEvent::Opened 事件:
///   1. 把 file:// URL 转 PathBuf
///   2. 过滤出 markdown 路径
///   3. 交给 file_windows::route_open 统一路由 (T30):
///      冷启动窗口期 → main pending + emit_to("main"); 热启动 → 新窗口/聚焦同路径窗口.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
fn on_opened(app_handle: &tauri::AppHandle, urls: &[tauri::Url]) {
    for url in urls {
        let path_opt = if url.scheme() == "file" {
            url.to_file_path().ok()
        } else {
            None
        };
        let Some(path) = path_opt else {
            continue;
        };
        if !is_markdown_path(path.to_string_lossy().as_ref()) {
            continue;
        }
        file_windows::route_open(app_handle, path);
    }
}
