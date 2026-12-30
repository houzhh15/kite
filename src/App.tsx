/**
 * App — 顶层装配 (T02 / T06 / T08 / T09 / T10 / T11).
 *
 * 设计依据: docs/design/compiled.md §3.4 + docs/plan/compiled.md Step 7 / Step 8 / Step 13.
 *
 * 三层结构:
 *   <Toaster />            — 全局 toast 列表.
 *   <Toolbar />            — 顶栏 (受控 onOpen + disabled=loading + 最近文件下拉).
 *   <Reader />             — 状态分发 (idle/loading/ok/error). T09: 嵌入 Outline/ProgressBar.
 *   <StatusBar />          — T09: 接收 progress + content 渲染顶部百分比 / 字数 / 行数.
 *   <ImageViewer />        — T08 step-4: 单例全屏模态 (随 useImageViewer 状态挂载).
 *   <SearchBar />          — T10: 页内查找浮层 (useSearch 单例 store 消费者).
 *   <ShortcutsHint />      — T11: 首启快捷键速查浮层 (基于 seenShortcutsHint).
 *
 * T10 增量:
 *   - useKeyboard() 在顶层挂载, 注册 Ctrl/Cmd+F 与 Esc 全局快捷键.
 *   - SearchBar 浮层挂在 App 顶层 (z-index 高于 Reader), 不破坏阅读布局.
 *   - Reader 内部通过 useSearch(content) 写入 content, 并用 <SearchHighlight>
 *     包裹 MarkdownRenderer 实现命中高亮注入 (post-render DOM 注入).
 *
 * T11 增量:
 *   - useProgress() 订阅 useScrollSpy.progress → progressStore (300ms debounce 落盘).
 *   - registerGlobalShortcuts(api) 注入 10 条快捷键 (open/find/zoom/theme/recent/scroll/esc).
 *   - tryRestoreLastPath() 在 progressStore.hydrated=true 后调一次 (FR-10).
 *   - restoreScrollAfterOpen() 在 Reader onMounted 后调一次 (FR-10).
 *   - ShortcutsHint 挂在顶层, hydrated 后判断是否首启.
 */

import { useCallback, useEffect, useRef, useState, lazy, Suspense } from 'react';
import { useTranslation } from 'react-i18next';

import { Toaster } from './components/Toaster';
import { Toolbar } from './components/Toolbar';
import { SkipLink } from './components/SkipLink';
import { Reader } from './components/Reader';
import { DragOverlay } from './components/DragOverlay';
import { StatusBar } from './components/StatusBar';
import { LinkTooltip } from './components/inline/LinkTooltip';
import { ImageViewer } from './components/ImageViewer';
import { SearchBar } from './components/SearchBar';
import { ShortcutsHint } from './components/ShortcutsHint';
// T15 (FR-01): React.lazy 接入 FileTree, 不阻塞首屏.
const FileTreeLazy = lazy(() => import('./components/FileTree').then((m) => ({ default: m.FileTree })));
import { useMarkdownDoc } from './hooks/useMarkdownDoc';
import { usePreferences } from './hooks/usePreferences';
import { useTheme } from './hooks/useTheme';
import { useFileDrop, createFileDropSource } from './hooks/useFileDrop';
import { useImageViewer } from './hooks/useImageViewer';
import { useProgress } from './hooks/useProgress';
import { useReaderFontSize } from './hooks/useReaderFontSize';
import { useReaderLineHeight } from './hooks/useReaderLineHeight';
import { useReaderCodeFontSize } from './hooks/useReaderCodeFontSize';
import { useFullscreen } from './hooks/useFullscreen';
// T26 (R-12 修复): 外部编辑器改回后刷新. focus / visibilitychange 触发, 也提供 reload() 给
// Toolbar 按钮 + Cmd/Ctrl+R 快捷键.
import { useFileChangeReload } from './hooks/useFileChangeReload';
import {
  registerGlobalShortcuts,
  unregisterGlobalShortcuts,
  type KeyboardShortcutApi,
} from './hooks/useKeyboard';
import { useDocStore } from './stores/docStore';
import { cycleTheme, usePrefStore } from './stores/prefStore';
import { useProgressStore } from './stores/progressStore';
import { useRecentStore } from './stores/recentStore';
import { useRecentDirsStore } from './stores/recentDirsStore';
import useFavoritesStore from './stores/favoritesStore';
import { useLayoutStore } from './stores/layoutStore';
import { useImageViewer as useImageViewerHook } from './hooks/useImageViewer';
import { useSearch } from './hooks/useSearch';
import { loadProgress, tauri as tauriApi, getPendingOpenFile } from './lib/tauri';
import { resolveStartup } from './lib/resolveStartup';
import { imageCache } from './lib/imageCache';
import { setWindowTitle } from './lib/window';
import { openInExternalEditor } from './lib/openInExternalEditor';
import { pushToast } from './lib/toast';
import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';
import { setWikilinkLoadFile } from './lib/wikilink/loadFileRef';

/**
 * waitProgressHydrated — T30 (R-36): 等 progressStore hydrate 完成.
 *
 * 旧实现用 progressHydrated selector 驱动 restore effect; 合并为单一启动链后,
 * restore 分支 (无 pending 时) 在这里订阅等待. 已 hydrate → 立即 resolve.
 */
function waitProgressHydrated(): Promise<void> {
  if (useProgressStore.getState().hydrated) return Promise.resolve();
  return new Promise((resolve) => {
    const unsub = useProgressStore.subscribe((s) => {
      if (s.hydrated) {
        unsub();
        resolve();
      }
    });
  });
}

export default function App(): JSX.Element {
  const { t } = useTranslation(); // T18 (FR-02): 4 个 toast 文案通过 t('app.*') 取值.
  usePreferences(); // T04: 顶层挂载, 启动 hydrate + 订阅 store debounced save.
  const { appliedTheme } = useTheme(); // T03/T17: 统一解析主题并传给 Mermaid 渲染链.
  // T21 (R-05 修复): 目录树根目录 — 不再是硬编码 null 占位.
  // 文件夹按钮 → treeOpen=true 触发 FileTree 渲染空态; 空态里点 "选择文件夹" 触发
  // Tauri directory dialog, 选完后 setTreeRootPath → FileTree 重渲染为目录树.
  const [treeRootPath, setTreeRootPath] = useState<string | null>(null);
  const treeOpen = useLayoutStore((s) => s.treeOpen);
  // T02: useMarkdownDoc 是文档加载的单一状态机入口. 必须先解构 loadFile,
  // 才能给 useFileDrop 注入 onFilePicked (R-07 修复, 否则 TDZ ReferenceError).
  const { state, open, retry, loadFile, tryRestoreLastPath, restoreScrollAfterOpen } = useMarkdownDoc();
  // R-07 修复: 拖拽必须走 useMarkdownDoc.loadFile, 让 reducer state 与 useDocStore 同步刷新.
  // Reader 渲染来源是 useMarkdownDoc reducer (state.doc.content), 不是 useDocStore —
  // 之前 useFileDrop 内部直接 setContent, 会导致「docStore 已切换, Reader 还显示旧文件」.
  useFileDrop(createFileDropSource, { onFilePicked: loadFile });
  // T12: 三个订阅型 hook 把档位写入 CSS 变量/根字号 (设计 §3.6.4-6).
  useReaderFontSize();
  useReaderLineHeight();
  useReaderCodeFontSize();
  const viewer = useImageViewer(); // T08: 订阅 image viewer 单例 store.
  const search = useSearch();
  // T16-P2 (FR-03): 全屏状态机在顶层挂载, 供快捷键 API 调用.
  const fullscreen = useFullscreen();
  // T26 (R-12 修复): 外部编辑器改回后刷新. 挂在 useMarkdownDoc.loadFile 之后, 让 hook
  // 内部用同一份 loadFile 回调. focus / visibilitychange 自动检查, 也提供 reload()
  // 给 Toolbar 按钮和 Cmd/Ctrl+R 快捷键.
  const { reload: reloadCurrent } = useFileChangeReload(loadFile, state.status);
  const scrollContainerRef = useRef<HTMLElement | null>(null);

  // T06: F-16 窗口标题联动.
  const docTitle = useDocStore((s) => s.state.title);
  useEffect(() => {
    void setWindowTitle(docTitle).catch((e) =>
      console.warn('[App] setWindowTitle failed:', e),
    );
  }, [docTitle]);

  // T08 step-5 (R-4 缓解): 文档切换 (currentPath 变化) 时清空 imageCache.
  const currentPath = useDocStore((s) => s.state.currentPath);
  useEffect(() => {
    imageCache.clear();
  }, [currentPath]);

  // T11: 启动 hydrate progressStore (FR-09 / FR-10 / FR-12).
  useEffect(() => {
    let cancelled = false;
    (async () => {
      try {
        const raw = await loadProgress();
        if (cancelled) return;
        useProgressStore.getState().hydrate(raw);
      } catch (err) {
        if (cancelled) return;
        const msg =
          typeof err === 'object' && err && 'code' in err && (err as { code: unknown }).code === 'ENCODING'
            ? t('app.progressCorrupted')
            : t('app.progressCorrupted');
        useProgressStore.getState().resetCorrupted(msg);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [t]);

  // T30 (R-36) 启动链 — 把 R-12/R-13 的两个竞争 effect 合并成一条确定性链 (D5):
  //   (1) 先注册 kite://open-file listen; (2) 再 await getPendingOpenFile (本窗口 pending);
  //   (3) Some → loadFile; None → 等 progressStore hydrate → tryRestoreLastPath.
  //
  // 为什么能根治「偶发打开上一次文件」:
  //   - 旧 open-file effect 是「先 pull 后注册 listen」: macOS 冷启动 odoc
  //     (RunEvent::Opened, 到达时刻不确定) 若落在 pull 之后、listen 注册之前,
  //     事件丢失, PendingOpen 已被 set 却没人接 → restore 用 progress.lastPath 顶上.
  //   - 现在 listen 先于 pull: listen 之前到达的 → pending 还在, pull 能拿到;
  //     listen 之后到达的 → 事件 handler 一定收得到. 任意时序都不丢.
  //   - 事件 handler 先置 openFileHandledRef 再 loadFile (supersede 语义):
  //     tryRestoreLastPath 的 inflight stamp 守卫 (R-08) 会放弃被覆盖的恢复结果.
  //   - 多窗口 (T30): 每个窗口只 pull 自己 label 的 pending (D2); 新文档窗口建窗前
  //     后端已写好 pending → 必然走 'open' 分支, 不会 restore 上一次文件.
  //   - StrictMode: 启动链用 started ref 保证只跑一次 (ref 跨双挂载保留); listen 与
  //     启动链同一 effect 同一链只注册一次, 因此 cleanup 不 unlisten — App 是根组件,
  //     真正销毁 = 关窗 (webview 整体销毁, 监听自然消失).
  const startupStartedRef = useRef(false);
  const openFileHandledRef = useRef(false);
  useEffect(() => {
    if (startupStartedRef.current) return;
    startupStartedRef.current = true;
    const handleOpenFile = (path: unknown): boolean => {
      if (typeof path !== 'string' || path.length === 0) return false;
      openFileHandledRef.current = true;
      void loadFile(path);
      return true;
    };
    void (async () => {
      // 1) 先注册热启动 listen — 保证之后任何时刻 emit 的事件都不会丢.
      // T30 (R-36) 修复: 必须用 getCurrentWebviewWindow().listen (target =
      // { kind: 'WebviewWindow', label }) 而不是 @tauri-apps/api/event 的默认 listen
      // (target = Any). Any 监听器在 tauri 2.11.5 listener.rs match_any_or_filter 里
      // 无条件匹配一切事件 → emit_to("main") 会投递到所有窗口的监听器 (违背 D4 窗口隔离).
      // getCurrentWebviewWindow() 在非 Tauri 环境 (dev web / vitest) 可能同步抛错,
      // 所以调用留在 try 内部, 保持静默降级.
      try {
        await getCurrentWebviewWindow().listen<string>('kite://open-file', (e) => {
          handleOpenFile(e.payload);
        });
      } catch (err) {
        // 非 Tauri 环境 (dev web / 测试) 预期失败, 静默降级.
        console.debug('[open-file] listen:', err);
      }
      // 2) 再拉本窗口的 pending (冷启动启动文件 / 新文档窗口建窗前写入的文件).
      let pending: string | null = null;
      try {
        pending = await getPendingOpenFile();
      } catch (err) {
        console.debug('[open-file] getPendingOpenFile:', err);
      }
      const decision = resolveStartup({ pending, progressLoaded: true });
      if (decision.action === 'open') {
        handleOpenFile(decision.path);
        return;
      }
      // 3) 无 pending → 等 progress hydrate → restore 上一次文件.
      await waitProgressHydrated();
      // 期间若事件抢先 loadFile (openFileHandledRef), 不再 restore.
      if (openFileHandledRef.current) return;
      void tryRestoreLastPath();
    })();
    // loadFile / tryRestoreLastPath 都是稳定 useCallback, 启动链只跑一次.
  }, [loadFile, tryRestoreLastPath]);

  // T11: Reader 挂载完成后, 一次性调 restoreScrollAfterOpen.
  const restoreScrollOnceRef = useRef(false);
  // T28 (F-46 / FR-03): 把 useMarkdownDoc.loadFile 暴露给 WikilinkLink (通过模块级 ref).
  //   WikilinkLink 嵌套在 MarkdownRenderer 内, 无法通过 props 拿到; 模块级 ref 是逃生通道.
  //   loadFile 是 useCallback 稳定引用, 此处 useEffect 只装一次.
  useEffect(() => {
    setWikilinkLoadFile(loadFile);
    return () => {
      setWikilinkLoadFile(null);
    };
  }, [loadFile]);

  const handleReaderMounted = useCallback((): void => {
    if (restoreScrollOnceRef.current) return;
    if (state.status !== 'ok') return;
    restoreScrollOnceRef.current = true;
    restoreScrollAfterOpen();
  }, [state.status, restoreScrollAfterOpen]);
  // 切换文档时重置一次性 flag.
  useEffect(() => {
    restoreScrollOnceRef.current = false;
  }, [currentPath]);

  // Reader 是 ScrollSpy 的唯一所有者；App 只保存整数百分比和滚动位置。
  const [readerProgress, setReaderProgress] = useState({
    path: null as string | null,
    progress: 0,
    scrollTop: 0,
  });
  const docContent = useDocStore((s) => s.state.content);

  const handleCurrentChange = useCallback((id: string | null, p: number): void => {
    if (import.meta.env.DEV) {
      console.debug('[outline] current:', id, 'progress:', p.toFixed(3));
    }
  }, []);

  const handleProgressChange = useCallback((progress: number, scrollTop: number): void => {
    setReaderProgress((previous) => {
      if (
        previous.path === currentPath
        && Math.round(previous.progress * 100) === Math.round(progress * 100)
      ) return previous;
      return { path: currentPath, progress, scrollTop };
    });
  }, [currentPath]);

  // T11: 仅持久化 Reader 已计算出的进度，不再创建第二个 ScrollSpy。
  useProgress(readerProgress);

  // T11: 注入 10 条全局快捷键 api (设计 §3.3.3).
  // T15 (FR-01/FR-04): 增加 toggleTree / historyBack / historyForward.
  // 注意: deps 只取 search 的稳定方法 (open/close/isOpenNow) + open + viewer 的稳定引用,
  // 避免 useSearch 返回新对象导致 effect 反复注册/卸载.
  const openSearchFn = search.open;
  const closeSearchFn = search.close;
  const isOpenFn = search.isOpenNow;
  const viewerCurrent = viewer.current;
  const viewerClose = viewer.close;
  useEffect(() => {
    const api: KeyboardShortcutApi = {
      isSearchOpen: isOpenFn,
      openSearch: openSearchFn,
      closeSearch: () => {
        if (!isOpenFn()) return false;
        closeSearchFn();
        return true;
      },
      closeTopOverlay: () => {
        // ImageViewer > SearchBar > RecentDrawer
        if (viewerCurrent) {
          viewerClose();
          return true;
        }
        if (isOpenFn()) {
          closeSearchFn();
          return true;
        }
        if (typeof window !== 'undefined') {
          // RecentDrawer 通过 CustomEvent 让 Toolbar 关闭.
          window.dispatchEvent(new CustomEvent('kite:close-recent-drawer'));
          return false;
        }
        return false;
      },
      openFile: () => {
        void open();
      },
      bumpFontSize: (delta) => {
        if (delta === 0) {
          // T12: Cmd/Ctrl+0 触发 resetReadingPrefs (字号 + 行高 + 代码块字号回默认).
          usePrefStore.getState().resetReadingPrefs();
          return;
        }
        const before = usePrefStore.getState().prefs.fontSizeId;
        usePrefStore.getState().cycleFontSize(delta);
        const after = usePrefStore.getState().prefs.fontSizeId;
        // 上限/下限钳制提示
        if (before === after) {
          pushToast({
            kind: 'info',
            message: delta > 0 ? t('app.fontSizeMax') : t('app.fontSizeMin'),
          });
        }
      },
      cycleTheme: () => {
        cycleTheme();
      },
      openRecentDrawer: () => {
        if (typeof window === 'undefined') return;
        window.dispatchEvent(new CustomEvent('kite:open-recent-drawer'));
      },
      scrollReaderTo: (pos) => {
        const container = scrollContainerRef.current
          ?? (typeof document !== 'undefined'
            ? document.querySelector<HTMLElement>('[data-testid="reader-scroll-container"]')
            : null);
        if (!container) return;
        if (pos === 'top') {
          container.scrollTo({ top: 0, behavior: 'smooth' });
        } else {
          container.scrollTo({ top: container.scrollHeight, behavior: 'smooth' });
        }
      },
      getReaderScrollEl: () => scrollContainerRef.current,
      // T15 (FR-01): Ctrl/Cmd+T 切换目录树.
      toggleTree: () => {
        useLayoutStore.getState().toggleTree();
      },
      // T15 (FR-04): 历史后退. 先检查 useDocStore 的 canGoBack (history 是单一来源),
      // 拿到目标路径 → 走 useMarkdownDoc.loadFile 让 Reader 渲染也跟着切换 (R-04).
      historyBack: () => {
        const docState = useDocStore.getState();
        if (!docState.canGoBack()) {
          pushToast({ kind: 'info', message: t('app.historyStart') });
          return;
        }
        // 同步把 cursor 移到目标位置, 再异步 load (与 useDocStore.moveCursor 行为一致).
        const nextCursor = docState.cursor - 1;
        useDocStore.setState(() => ({ cursor: nextCursor }));
        const target = useDocStore.getState().history[nextCursor];
        if (target) void loadFile(target);
      },
      // T15 (FR-04): 历史前进. 同上, 但 delta=+1.
      historyForward: () => {
        const docState = useDocStore.getState();
        if (!docState.canGoForward()) {
          pushToast({ kind: 'info', message: t('app.historyEnd') });
          return;
        }
        const nextCursor = docState.cursor + 1;
        useDocStore.setState(() => ({ cursor: nextCursor }));
        const target = useDocStore.getState().history[nextCursor];
        if (target) void loadFile(target);
      },
      // T16-P2 (FR-03): 切换全屏 (Cmd+Ctrl+F / F11).
      toggleFullscreen: () => {
        void fullscreen.toggle();
      },
      // T24 (F-26): 在外部编辑器中打开当前文档 (Cmd/Ctrl+E).
      // 派发 CustomEvent 让 App.tsx 内统一事件 handler 处理 (与 Toolbar 按钮共用一份).
      openExternalEditor: () => {
        if (typeof window === 'undefined') return;
        window.dispatchEvent(new CustomEvent('kite:open-external-editor'));
      },
      // T26 (R-12 修复): 重新加载当前文档 (Cmd/Ctrl+R / Toolbar 按钮).
      // useFileChangeReload 内部忽略 mtime 短路, 强制 loadFile; 完成后自动同步 mtime.
      reload: () => {
        reloadCurrent();
      },
    };
    registerGlobalShortcuts(api);
    return () => {
      unregisterGlobalShortcuts();
    };
    // openSearchFn / closeSearchFn / isOpenFn / viewerCurrent / viewerClose 已展开为稳定引用.
    // open / loadFile 在 deps 中保证最新 (用户可能在后续重新创建).
  }, [open, loadFile, openSearchFn, closeSearchFn, isOpenFn, viewerCurrent, viewerClose, fullscreen, reloadCurrent]);

  // T11: Toolbar 监听 CustomEvent 切换最近抽屉 (与 Cmd/Ctrl+Shift+P 联动).
  // 这里仅占位 — 真实逻辑在 Toolbar.tsx 内.

  // T24 (F-26): 监听 CustomEvent 'kite:open-external-editor' (由 Toolbar 按钮
  //   或快捷键 api 派发). 读 useMarkdownDoc.state.doc.path → 调 lib/openInExternalEditor.
  //   status !== 'ok' 或 doc 为空 → 推 info toast 后返回 (AC-02-3 静默分支).
  useEffect(() => {
    const handler = (): void => {
      if (state.status !== 'ok' || !state.doc?.path) {
        pushToast({ kind: 'info', message: t('externalEditor.buttonLabelDisabled') });
        return;
      }
      void openInExternalEditor(state.doc.path).catch((err) => {
        // IPCUnavailableError 由 lib 内部 console.debug, 这里不重复.
        if (!(err instanceof Error && err.name === 'IPCUnavailableError')) {
          console.warn('[App] openInExternalEditor failed:', err);
        }
      });
    };
    window.addEventListener('kite:open-external-editor', handler);
    return () => {
      window.removeEventListener('kite:open-external-editor', handler);
    };
  }, [state, t]);

  // SSR / build 时 tauriApi 会被 tree-shake; 这里显式引用以保留类型.
  void tauriApi;
  void useImageViewerHook;
  void useRecentStore;

  // T25 (F-27): 启动期 hydrate 最近目录列表. 不阻塞首屏 (NFR-S-01);
  // 失败仅 console.warn, 不抛错, 与 recentStore.load 行为一致.
  useEffect(() => {
    void useRecentDirsStore.getState().load();
  }, []);

  // 收藏 (favorites): 启动期 hydrate. 失败兜底为空快照, UI 不崩.
  useEffect(() => {
    void useFavoritesStore.getState().load();
  }, []);

  // T25 (F-27): handleRootPathChange 包装层 — 选完目录时, 写入最近目录历史.
  // 写入策略: 来自 dialog 显式选择的 path (必然合法) 才 push; 来自 RecentDirList
  // 点击的 path 走 setTreeRootPath(p) 但**不**调 push (避免重复置顶).
  // 设计 §2.2.1 / §2.2.2.
  const handleRootPathChange = (path: string): void => {
    setTreeRootPath(path);
    useRecentDirsStore.getState().push(path);
  };

  // T25 (F-27): handleReselectRoot 包装层 — 弹二次确认, 确认后清空 treeRootPath.
  // 不联动 docStore.history / docStore.currentPath (与重选目录解耦).
  const handleReselectRoot = (): void => {
    const ok = window.confirm(
      `${t('tree.reselectConfirmTitle')}\n\n${t('tree.reselectConfirmMsg')}`,
    );
    if (!ok) return;
    setTreeRootPath(null);
  };

  return (
    <div className="flex h-screen w-screen flex-col bg-bg text-fg">
      <SkipLink />
      <Toaster />
      <LinkTooltip />
      <DragOverlay />
      <Toolbar
        disabled={state.status === 'loading'}
        appliedTheme={appliedTheme}
        onOpen={open}
        // T20 (R-04 关键修复): RecentList 列表项点击 → 必须走 App.tsx 内
        // 同一份 useMarkdownDoc() 的 loadFile, 这样 OPEN_OK dispatch 才
        // 会进入 App.tsx 绑定的 Reader 渲染路径. 之前版本 RecentList 内部
        // 自己 useMarkdownDoc() 拿到一个独立的 hook 实例, 调 loadFile
        // 只更新 RecentList 自己的 reducer, Reader 完全看不到, content/outline
        // 永远保持上一份文件. 这次改为 prop 注入, 共享 App.tsx 实例.
        onLoadFile={(p) => {
          void loadFile(p);
        }}
        // T19 (FR-04): 将后/前回调显式注入, 让 Toolbar 走 useMarkdownDoc.loadFile
        // (而非 useDocStore.moveCursor) 以保证 Reader 跟着切换文档.
        onBack={() => {
          const ds = useDocStore.getState();
          if (!ds.canGoBack()) {
            pushToast({ kind: 'info', message: t('app.historyStart') });
            return;
          }
          const nextCursor = ds.cursor - 1;
          useDocStore.setState(() => ({ cursor: nextCursor }));
          const target = useDocStore.getState().history[nextCursor];
          if (target) void loadFile(target);
        }}
        onForward={() => {
          const ds = useDocStore.getState();
          if (!ds.canGoForward()) {
            pushToast({ kind: 'info', message: t('app.historyEnd') });
            return;
          }
          const nextCursor = ds.cursor + 1;
          useDocStore.setState(() => ({ cursor: nextCursor }));
          const target = useDocStore.getState().history[nextCursor];
          if (target) void loadFile(target);
        }}
        // T26 (R-12 修复): 重新加载按钮 (Toolbar 内按钮 + Cmd/Ctrl+R 都走 reloadCurrent).
        onReload={reloadCurrent}
      />
      {/* T21 (R-05 修复): 主内容区 — 目录树 + Reader 三栏 flex.
          - 目录树仅 treeOpen 时渲染, 宽度由 FileTree 内部自管理 (T26 R-12 修复:
            拖拽手柄 + localStorage 持久化), 初始 280px.
          - treeOpen=false → 仅 Reader, 占满整行.
          - 旧实现用 position:fixed top-50px left-0 覆盖在 Reader 上方, 用户体验: 打开目录树时文档被遮挡 280px.
            现在改为 inline flex, 挤压 Reader 空间, 不会遮挡.
          - T26 增量: aside wrapper 从 App.tsx 下放到 FileTree, 因此这里只渲染
            <FileTree /> + Suspense fallback; fallback 用同样的 280px 占位,
            避免加载期间 Reader 闪跳 (placeholder 与正常态尺寸一致). */}
      <div className="flex min-h-0 flex-1 overflow-hidden">
        {treeOpen && (
          <Suspense
            fallback={
              <div className="w-[280px] shrink-0 border-r border-fg/20 bg-bg p-4 text-sm text-muted">…</div>
            }
          >
            <FileTreeLazy
              rootPath={treeRootPath}
              onRootPathChange={handleRootPathChange}
              onReselectRoot={handleReselectRoot}
              onOpenFile={(p) => void loadFile(p)}
            />
          </Suspense>
        )}
        <Reader
          state={state}
          appliedTheme={appliedTheme}
          onRetry={retry}
          onOpen={open}
          onRenderError={() => {
            // Reader 内部 ErrorBoundary 捕获渲染异常 (例如插件 panic).
          }}
          docTitle={docTitle}
          onCurrentChange={handleCurrentChange}
          onProgressChange={handleProgressChange}
          onMounted={handleReaderMounted}
        />
      </div>
      <StatusBar progress={readerProgress.progress} content={docContent} />
      {viewer.current ? (
        <ImageViewer src={viewer.current.src} alt={viewer.current.alt} onClose={viewer.close} />
      ) : null}
      <SearchBar />
      <ShortcutsHint />
    </div>
  );
}
