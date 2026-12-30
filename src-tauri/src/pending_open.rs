// src-tauri/src/pending_open.rs — 多窗口「待打开 markdown 路径」与窗口路由纯状态
// (T30 / R-36).
//
// 责任:
//   1. is_markdown_path: 判定 argv-like 字符串是否 markdown 路径 (不做存在性检查).
//   2. PendingOpen: 「待打开路径」从全局单槽 (旧 R-12 设计) 升级为 **按窗口 label 的 map**.
//      每个窗口 (冷启动 main / 每个新建 doc-{n} 窗口) 各占一个槽; 前端各窗口通过
//      get_pending_open_file 拉自己窗口的槽 (take 一次性消费).
//   3. 同文件去重表 (canonical path → 窗口 label) 与 doc-{n} 标签分配: 供
//      services::file_windows 实现「同路径已有窗口 → focus, 否则新建」.
//   4. main_pulled 标志: main 窗口前端首次完成 get_pending_open_file 时置位.
//      services::file_windows::route_open 用它做冷/热启动判定:
//      未置位 = 冷启动窗口期 → 路由到 main; 已置位 = 热启动 → 新建/聚焦窗口.
//
// 为什么从单槽改 per-window (T30):
//   - 旧设计 Mutex<Option<PathBuf>> 只有一个槽, 多窗口后无法表达「每个窗口各自的启动文件」.
//   - 旧前端靠两个 effect 竞争 take() (R-12/R-13 的 ref 补丁) 在时序上丢事件;
//     现在后端在**建窗前**写入对应窗口的 pending, 前端用「先 listen 后 pull」的确定性链
//     (App.tsx T30) 接住, 不再依赖两个 effect 的竞争.
//
// 设计依据: docs/design/compiled.md §3.2 (IPC 设计) 衍生的小服务.
// 与 read_markdown_file / open_external_url 等并列, 一个职责一个文件.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

/// main 窗口 label — 与 tauri.conf.json app.windows[0] 的默认 label 一致.
pub const MAIN_WINDOW: &str = "main";

/// 新建文档窗口 label 前缀: `doc-{n}`.
/// 只含 [A-Za-z0-9-_]: capabilities 的 windows glob (`doc-*`) 才能匹配,
/// 否则新窗口拿不到 core:default / dialog / opener 权限 (event listen 会失败).
pub const DOC_WINDOW_PREFIX: &str = "doc-";

/// 冷/热启动路由目标 (纯函数决定, 单测友好).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteTarget {
    /// 冷启动窗口期 (main 前端尚未 pull): 写 main 的 pending + emit_to("main").
    ColdMain,
    /// 热启动 (main 已 pull): 新建窗口 / 聚焦同路径已有窗口.
    NewOrFocus,
}

/// decide_route_target — D3 冷/热判定 (T30 修复: 冷槽只服务一个文件).
///   - main_pulled=false 且 cold_main_served=false → 冷启动窗口期 → ColdMain
///   - main 已 pull 或冷槽已被消费 → 热启动 → NewOrFocus
///
/// 为什么需要 cold_main_served (缺陷修复): 旧判定只看 main_pulled, 冷窗口期内每个
/// 到达的文件都会写 main 冷槽 → 后者覆盖前者 (macOS 多选冷启动只留最后一个;
/// Windows argv 首文件会被快速二次双击的转发覆盖). 冷槽消费后必须落到 NewOrFocus.
pub fn decide_route_target(main_pulled: bool, cold_main_served: bool) -> RouteTarget {
    if main_pulled || cold_main_served {
        RouteTarget::NewOrFocus
    } else {
        RouteTarget::ColdMain
    }
}

/// 从 argv 里提取所有 markdown 路径 (保持出现顺序; 非 md / flag 忽略).
/// argv[0] (可执行文件路径) 不是 md 扩展名, 会被 is_markdown_path 自然过滤.
pub fn markdown_args<I: IntoIterator<Item = String>>(args: I) -> Vec<PathBuf> {
    args.into_iter()
        .filter(|a| is_markdown_path(a))
        .map(PathBuf::from)
        .collect()
}

/// 冷启动 argv 多文件切分 (D1/D7):
///   - 第一个 → main 窗口的 pending (避免启动出现「空主页 + 文档窗」并排);
///   - 其余 → 由 setup 钩子逐个建文档窗口.
pub fn split_cold_start_paths(paths: Vec<PathBuf>) -> (Option<PathBuf>, Vec<PathBuf>) {
    let mut it = paths.into_iter();
    let first = it.next();
    (first, it.collect())
}

/// 缓存 "待打开的 markdown 路径" + 窗口注册表状态.
///
/// 注入方式: `app.manage(PendingOpen::default())`.
/// 读取方式: `tauri::State<'_, PendingOpen>`.
#[derive(Default)]
pub struct PendingOpen(Mutex<Inner>);

#[derive(Default)]
struct Inner {
    /// 窗口 label -> 待打开路径 (每窗口至多一个; take 后清空).
    pending: HashMap<String, PathBuf>,
    /// canonical path 字符串键 -> 窗口 label (同文件去重: 已开窗口 → focus).
    path_to_label: HashMap<String, String>,
    /// 下一个 doc 窗口编号 (进程内单调递增, 永不复用 → label 唯一).
    next_doc_id: u64,
    /// main 窗口前端是否已完成首次 get_pending_open_file (冷/热启动判定).
    main_pulled: bool,
    /// main 冷槽是否已被消费 (argv 首文件 / 冷窗口期第一个 OS 级打开).
    /// 消费后冷窗口期的后续文件不再挤进 main, 改走 NewOrFocus (新建窗口).
    cold_main_served: bool,
}

impl PendingOpen {
    /// 给指定窗口写待打开路径.
    /// 已有值时: 同路径忽略 (避免把刚 take 走的覆盖回去); 不同路径覆盖 (取最新).
    pub fn set_for(&self, label: &str, p: PathBuf) {
        if let Ok(mut g) = self.0.lock() {
            match g.pending.get(label) {
                Some(existing) if existing == &p => {}
                _ => {
                    g.pending.insert(label.to_string(), p);
                }
            }
        }
    }

    /// 原子地读出并清空指定窗口的待打开路径. 返回 None 表示该窗口无挂起文件.
    pub fn take_for(&self, label: &str) -> Option<PathBuf> {
        self.0.lock().ok().and_then(|mut g| g.pending.remove(label))
    }

    /// 尝试把 p 写入 main 冷槽 (原子: 判定 + 写入 + 置 cold_main_served).
    /// 返回 true 表示本调用消费了冷槽 (调用方负责 emit_to("main")); false 表示冷槽
    /// 已被 main pull / 前一个冷文件消费, 调用方应走 NewOrFocus (新建/聚焦窗口).
    /// 消费后 pending 里的 main 值不会被后续冷文件覆盖 (修复多选冷启动丢文件).
    pub fn try_claim_cold_main(&self, p: PathBuf) -> bool {
        if let Ok(mut g) = self.0.lock() {
            if decide_route_target(g.main_pulled, g.cold_main_served) != RouteTarget::ColdMain {
                return false;
            }
            g.pending.insert(MAIN_WINDOW.to_string(), p);
            g.cold_main_served = true;
            return true;
        }
        false
    }

    /// main 冷槽是否已被消费.
    pub fn is_cold_main_served(&self) -> bool {
        self.0.lock().map(|g| g.cold_main_served).unwrap_or(false)
    }

    /// main 窗口前端完成首次 pull (冷启动窗口期结束).
    pub fn mark_main_pulled(&self) {
        if let Ok(mut g) = self.0.lock() {
            g.main_pulled = true;
        }
    }

    /// main 窗口前端是否已完成首次 pull.
    pub fn is_main_pulled(&self) -> bool {
        self.0.lock().map(|g| g.main_pulled).unwrap_or(false)
    }

    /// 分配一个全新的 doc 窗口 label (`doc-{n}`). 进程内单调递增, 不复用.
    pub fn alloc_label(&self) -> String {
        if let Ok(mut g) = self.0.lock() {
            g.next_doc_id += 1;
            return format!("{DOC_WINDOW_PREFIX}{}", g.next_doc_id);
        }
        // Mutex 中毒 (不应发生) 时仍给出语法合法且大概率唯一的 label.
        format!("{DOC_WINDOW_PREFIX}x")
    }

    /// 记录 canonical path 键 → 窗口 label (同文件去重).
    pub fn bind_path(&self, path_key: &str, label: &str) {
        if let Ok(mut g) = self.0.lock() {
            g.path_to_label
                .insert(path_key.to_string(), label.to_string());
        }
    }

    /// 查 canonical path 键对应的已有窗口 label.
    pub fn label_for_path(&self, path_key: &str) -> Option<String> {
        self.0
            .lock()
            .ok()
            .and_then(|g| g.path_to_label.get(path_key).cloned())
    }

    /// 当前已开的 doc 窗口数 (canonical path→label 映射表长度).
    /// T30 窗口位置修复用: 新窗级联级数 k = (doc_window_count() % 7) + 1 —
    /// 数据只读暴露, 不参与路由判定.
    pub fn doc_window_count(&self) -> usize {
        self.0.lock().map(|g| g.path_to_label.len()).unwrap_or(0)
    }

    /// 窗口销毁 (WindowEvent::Destroyed) 或建窗失败时清理:
    /// 清掉该 label 的 pending 与所有指向它的 path_to_label 映射.
    pub fn unbind_window(&self, label: &str) {
        if let Ok(mut g) = self.0.lock() {
            g.pending.remove(label);
            g.path_to_label.retain(|_, v| v != label);
        }
    }
}

/// 判断一个 argv-like 字符串是否像是 markdown 文件路径.
///   - 非空 + 非 flag (不以 '-' 起头) + 扩展名命中白名单 (大小写不敏感).
///   - 不做 path 存在性检查: argv 可能是相对路径或 sandbox 内路径,
///     由 read_markdown_file 内部 fs 报错更合适, 这里只做语法层过滤.
pub fn is_markdown_path(raw: &str) -> bool {
    if raw.is_empty() || raw.starts_with('-') {
        return false;
    }
    let p = std::path::Path::new(raw);
    match p.extension().and_then(|e| e.to_str()) {
        Some(ext) => {
            let lower = ext.to_ascii_lowercase();
            matches!(lower.as_str(), "md" | "markdown" | "mdown" | "mkd" | "mdx")
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- 旧 PendingOpen 单槽测试的 per-window 迁移 (T30) ----

    #[test]
    fn pending_open_default_is_empty() {
        let s = PendingOpen::default();
        assert!(s.take_for(MAIN_WINDOW).is_none());
        assert!(s.take_for("doc-1").is_none());
    }

    #[test]
    fn set_then_take_returns_path() {
        let s = PendingOpen::default();
        s.set_for(MAIN_WINDOW, PathBuf::from("/a/b/c.md"));
        assert_eq!(
            s.take_for(MAIN_WINDOW).unwrap().to_string_lossy(),
            "/a/b/c.md"
        );
    }

    #[test]
    fn take_is_single_shot() {
        let s = PendingOpen::default();
        s.set_for(MAIN_WINDOW, PathBuf::from("/x.md"));
        let _ = s.take_for(MAIN_WINDOW);
        assert!(
            s.take_for(MAIN_WINDOW).is_none(),
            "take must be single-shot"
        );
    }

    #[test]
    fn set_same_path_is_idempotent() {
        let s = PendingOpen::default();
        s.set_for(MAIN_WINDOW, PathBuf::from("/a.md"));
        s.set_for(MAIN_WINDOW, PathBuf::from("/a.md"));
        assert_eq!(s.take_for(MAIN_WINDOW).unwrap().to_string_lossy(), "/a.md");
    }

    #[test]
    fn newer_path_overrides_older() {
        let s = PendingOpen::default();
        s.set_for(MAIN_WINDOW, PathBuf::from("/a.md"));
        s.set_for(MAIN_WINDOW, PathBuf::from("/b.md"));
        assert_eq!(s.take_for(MAIN_WINDOW).unwrap().to_string_lossy(), "/b.md");
    }

    // ---- T30 新增: per-window 隔离语义 ----

    #[test]
    fn per_window_pending_is_isolated() {
        let s = PendingOpen::default();
        s.set_for(MAIN_WINDOW, PathBuf::from("/main.md"));
        s.set_for("doc-1", PathBuf::from("/doc1.md"));
        assert_eq!(s.take_for("doc-1").unwrap().to_string_lossy(), "/doc1.md");
        // take doc-1 不影响 main.
        assert_eq!(
            s.take_for(MAIN_WINDOW).unwrap().to_string_lossy(),
            "/main.md"
        );
        // doc-1 已被 take 走, 是单次消费.
        assert!(s.take_for("doc-1").is_none());
    }

    #[test]
    fn take_for_unknown_window_is_none() {
        let s = PendingOpen::default();
        s.set_for(MAIN_WINDOW, PathBuf::from("/a.md"));
        assert!(s.take_for("doc-99").is_none());
        // main 的 pending 未被污染.
        assert_eq!(s.take_for(MAIN_WINDOW).unwrap().to_string_lossy(), "/a.md");
    }

    // ---- T30 新增: label 唯一性 ----

    #[test]
    fn alloc_label_is_unique_and_well_formed() {
        let s = PendingOpen::default();
        let a = s.alloc_label();
        let b = s.alloc_label();
        let c = s.alloc_label();
        assert_ne!(a, b);
        assert_ne!(b, c);
        assert_ne!(a, c);
        for label in [&a, &b, &c] {
            assert!(label.starts_with(DOC_WINDOW_PREFIX));
            // 只含 [A-Za-z0-9-_] — capabilities glob `doc-*` 与窗口 label 规则都要求.
            assert!(
                label
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'),
                "label must be [A-Za-z0-9-_] only: {label}"
            );
        }
    }

    // ---- T30 新增: 同路径去重 (canonical path 键 → label) ----

    #[test]
    fn bind_path_then_lookup_returns_label() {
        let s = PendingOpen::default();
        let label = s.alloc_label();
        s.bind_path("/tmp/x.md", &label);
        assert_eq!(s.label_for_path("/tmp/x.md"), Some(label));
        assert_eq!(s.label_for_path("/tmp/other.md"), None);
    }

    #[test]
    fn unbind_window_clears_pending_and_path_mapping() {
        let s = PendingOpen::default();
        let label = s.alloc_label();
        s.set_for(&label, PathBuf::from("/tmp/x.md"));
        s.bind_path("/tmp/x.md", &label);
        s.unbind_window(&label);
        assert!(s.take_for(&label).is_none());
        assert_eq!(s.label_for_path("/tmp/x.md"), None);
    }

    #[test]
    fn unbind_window_only_clears_its_own_mapping() {
        let s = PendingOpen::default();
        let a = s.alloc_label();
        let b = s.alloc_label();
        s.bind_path("/tmp/a.md", &a);
        s.bind_path("/tmp/b.md", &b);
        s.unbind_window(&a);
        assert_eq!(s.label_for_path("/tmp/a.md"), None);
        assert_eq!(s.label_for_path("/tmp/b.md"), Some(b));
    }

    #[test]
    fn doc_window_count_tracks_bind_and_unbind() {
        // T30 窗口位置修复: 级联级数 k 依赖已开 doc 窗口数.
        let s = PendingOpen::default();
        assert_eq!(s.doc_window_count(), 0);
        let a = s.alloc_label();
        let b = s.alloc_label();
        s.bind_path("/tmp/a.md", &a);
        assert_eq!(s.doc_window_count(), 1);
        s.bind_path("/tmp/b.md", &b);
        assert_eq!(s.doc_window_count(), 2);
        // 窗口销毁清理后计数回落.
        s.unbind_window(&a);
        assert_eq!(s.doc_window_count(), 1);
    }

    // ---- T30 新增: 冷/热启动路由判定 (修复: 冷槽只服务一个文件) ----

    #[test]
    fn route_target_is_cold_before_main_pulled() {
        let s = PendingOpen::default();
        assert!(!s.is_main_pulled());
        assert!(!s.is_cold_main_served());
        assert_eq!(
            decide_route_target(s.is_main_pulled(), s.is_cold_main_served()),
            RouteTarget::ColdMain
        );
    }

    #[test]
    fn route_target_is_warm_after_main_pulled() {
        let s = PendingOpen::default();
        s.mark_main_pulled();
        assert!(s.is_main_pulled());
        assert_eq!(
            decide_route_target(s.is_main_pulled(), s.is_cold_main_served()),
            RouteTarget::NewOrFocus
        );
    }

    #[test]
    fn route_target_is_warm_after_cold_main_served() {
        // 冷槽已消费 (即使 main 还没 pull) → 后续文件走 NewOrFocus, 不挤进 main.
        assert_eq!(decide_route_target(false, true), RouteTarget::NewOrFocus);
    }

    #[test]
    fn try_claim_cold_main_first_succeeds_then_subsequent_files_go_new_window() {
        let s = PendingOpen::default();
        // 冷窗口期第一个文件 → 消费冷槽.
        assert!(s.try_claim_cold_main(PathBuf::from("/A.md")));
        assert!(s.is_cold_main_served());
        // 后续文件 → 不能再 claim (走 NewOrFocus 建 doc 窗口).
        assert!(!s.try_claim_cold_main(PathBuf::from("/B.md")));
        assert!(!s.try_claim_cold_main(PathBuf::from("/C.md")));
        // main 冷槽仍是第一个文件 A, 不被 B/C 覆盖.
        assert_eq!(s.take_for(MAIN_WINDOW).unwrap().to_string_lossy(), "/A.md");
    }

    #[test]
    fn try_claim_cold_main_fails_after_main_pulled() {
        let s = PendingOpen::default();
        s.mark_main_pulled();
        assert!(!s.try_claim_cold_main(PathBuf::from("/late.md")));
        assert!(s.take_for(MAIN_WINDOW).is_none());
    }

    #[test]
    fn cold_start_multi_select_routes_a_to_main_b_c_to_doc_windows() {
        // macOS 冷启动多选双击 (一次 Opened 带 A/B/C 三个 URL):
        // A → main; B/C → doc-1 / doc-2 新窗口 (不再全部挤进 main 后者覆盖前者).
        let s = PendingOpen::default();
        let mut routed: Vec<(String, String)> = Vec::new();
        for path in ["/A.md", "/B.md", "/C.md"] {
            let p = PathBuf::from(path);
            if s.try_claim_cold_main(p.clone()) {
                routed.push(("main".to_string(), path.to_string()));
            } else {
                let label = s.alloc_label();
                s.set_for(&label, p);
                routed.push((label, path.to_string()));
            }
        }
        assert_eq!(
            routed,
            vec![
                ("main".to_string(), "/A.md".to_string()),
                ("doc-1".to_string(), "/B.md".to_string()),
                ("doc-2".to_string(), "/C.md".to_string()),
            ]
        );
        assert_eq!(s.take_for(MAIN_WINDOW).unwrap().to_string_lossy(), "/A.md");
        assert_eq!(s.take_for("doc-1").unwrap().to_string_lossy(), "/B.md");
        assert_eq!(s.take_for("doc-2").unwrap().to_string_lossy(), "/C.md");
    }

    #[test]
    fn argv_cold_file_is_not_overwritten_by_rapid_second_open() {
        // Windows argv 冷启动: argv 首文件先占冷槽; 冷窗口期内快速二次双击 (single-instance
        // 转发) 的第二个文件不能再写 main → argv 文件保持待打开.
        let s = PendingOpen::default();
        assert!(s.try_claim_cold_main(PathBuf::from("/argv.md")));
        // 二次双击的转发文件 claim 失败 → 调用方走 NewOrFocus 新建窗口.
        assert!(!s.try_claim_cold_main(PathBuf::from("/second.md")));
        assert_eq!(
            s.take_for(MAIN_WINDOW).unwrap().to_string_lossy(),
            "/argv.md"
        );
    }

    // ---- T30 新增: argv 多文件切分 ----

    #[test]
    fn markdown_args_keeps_all_md_in_order_and_filters_others() {
        let args: Vec<String> = [
            "/Applications/KITE.app/Contents/MacOS/kite", // argv[0]: exe, 不是 md
            "/tmp/a.md",
            "--flag",
            "/tmp/notes.txt",
            "/tmp/b.markdown",
        ]
        .iter()
        .map(|x| x.to_string())
        .collect();
        let got = markdown_args(args);
        let got_str: Vec<String> = got
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert_eq!(got_str, vec!["/tmp/a.md", "/tmp/b.markdown"]);
    }

    #[test]
    fn split_cold_start_paths_first_to_main_rest_are_extras() {
        let (first, extras) = split_cold_start_paths(vec![
            PathBuf::from("/a.md"),
            PathBuf::from("/b.md"),
            PathBuf::from("/c.md"),
        ]);
        assert_eq!(first.unwrap().to_string_lossy(), "/a.md");
        let extras_str: Vec<String> = extras
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert_eq!(extras_str, vec!["/b.md", "/c.md"]);
    }

    #[test]
    fn split_cold_start_paths_handles_empty_and_single() {
        let (first, extras) = split_cold_start_paths(vec![]);
        assert!(first.is_none());
        assert!(extras.is_empty());

        let (first, extras) = split_cold_start_paths(vec![PathBuf::from("/only.md")]);
        assert_eq!(first.unwrap().to_string_lossy(), "/only.md");
        assert!(extras.is_empty());
    }

    // ---- is_markdown_path (原有测试保持不变) ----

    #[test]
    fn is_markdown_path_matches_known_extensions() {
        assert!(is_markdown_path("/abs/README.md"));
        assert!(is_markdown_path("relative.Markdown"));
        assert!(is_markdown_path("./a/b.MDOWN"));
        assert!(is_markdown_path("x.MKD"));
        assert!(is_markdown_path("a.mdx"));
    }

    #[test]
    fn is_markdown_path_rejects_non_markdown() {
        assert!(!is_markdown_path("/x.txt"));
        assert!(!is_markdown_path("/x"));
        assert!(!is_markdown_path(""));
        assert!(!is_markdown_path("--flag"));
        assert!(!is_markdown_path("-h"));
    }
}
