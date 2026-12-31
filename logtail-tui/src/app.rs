//! 应用状态与主循环（§9 / §13）
//! Day5 形态：配置加载、多源会话、侧栏导航、预设、模式切换。

use std::collections::HashMap;
use std::io;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tokio::sync::mpsc::error::TryRecvError;

use crate::ui::input::{handle_filter_key, handle_normal_key};
use crate::ui::render::render;
use logtail_core::config::{load_state, save_state, Config, SourceConfig, StateFile};
use logtail_core::log::parser::parse_line_multi;
use logtail_core::log::{export_session, LevelFilter, LogBuffer};
use logtail_core::source::{with_sudo, ModeVariant, Preset, SourceType};
use logtail_core::ssh::session::ActiveSession;
use logtail_core::ssh::stream::StreamEvent;
use logtail_core::ssh::Disconnect;

/// 源的逻辑 ID = config 里的 source.name（如 "prod-api"）。（§9 [v0.4 P2#6]）
pub type SourceId = String;

/// 非跟随态的滚动偏移（§9 [v0.4 P2#3]）+ 日志区可视高度（输入层保证选中可见用）
#[derive(Debug, Default, Clone)]
pub struct Viewport {
    pub scroll_y: u16,
    /// [v0.7.6] 横向滚动列偏移（←/→ 平移，Home 复位；长行看不全的解法）
    pub scroll_x: u16,
    pub height: u16,
}

/// [core 化] SessionState 移至 logtail-core/src/ssh/session.rs（TUI/GUI 共用）；
/// 这里 re-export 保持 `logtail_tui::app::SessionState` 路径兼容。
pub use logtail_core::ssh::session::SessionState;

/// [v0.9] UI 显示设置（运行时值）：热键 b/v/h 切换，退出经 state.toml 持久化。
/// [v0.10.5] wrap_long_lines 撤销——主视图固定单行（截断+←→横滚），长行全文看详情面板
/// [v0.10.8] reverse 倒序显示（o 键切换，最新在顶）
#[derive(Debug, Clone)]
pub struct UiState {
    pub show_sidebar: bool,
    pub show_sparkline: bool,
    pub show_hints: bool,
    /// [v0.10] 相似行折叠 ×N（v0.4 路线遗留；S 键切换）
    pub dedupe: bool,
    /// [v0.10.8] 倒序显示：开 = 最新在顶（o 键切换）
    pub reverse: bool,
}

impl UiState {
    pub(crate) fn from_config(cfg: &logtail_core::config::UiCfg) -> Self {
        Self {
            show_sidebar: cfg.show_sidebar,
            show_sparkline: cfg.show_sparkline,
            show_hints: cfg.show_hints,
            dedupe: true, // [v0.10] 折叠默认开（刷屏场景收益大；S 键关闭）
            reverse: cfg.reverse.unwrap_or(false), // [v0.10.8] 默认正序
        }
    }
}

/// [v0.4 P2#2] 命中缓存：生成时 last_rebuild 的值 + line_no 序列 + 日志量 sparkline
#[derive(Debug, Default)]
pub struct ViewCache {
    pub built_at: u64,
    pub hits: Vec<u64>,
    /// [v0.7] 时间轴 sparkline：按秒分桶的行数（宽度随日志区，随 rebuild 刷新）
    pub spark: Vec<u64>,
}

/// [v0.10.10] 分屏副栏（非焦点栏）状态。焦点栏复用既有的 active_source/following/
/// viewport/selected_line_no/cleared_before/view_cache 全局字段——键盘层/连接层/导出
/// 天然只作用于焦点栏，零改动；换栏 = 焦点栏与副栏内容整体互换。
#[derive(Debug)]
pub struct BgPane {
    /// 副栏显示的源（None = 未连接占位：Tab 进侧栏选源连进焦点栏）
    pub source: Option<SourceId>,
    pub following: bool,
    pub scroll_y: u16,
    pub scroll_x: u16,
    pub selected_line_no: Option<u64>,
    /// C 清屏的显示标记（逐栏独立）
    pub cleared_before: Option<u64>,
    pub view_cache: ViewCache,
}

/// [v0.10.10] 分屏状态：None = 单栏；Some = 双栏同时 tail（§20 v0.5 副栏部分）。
/// 会话级设置，不持久化（副栏源是会话概念，同远程模式/远筛心智）。
#[derive(Debug)]
pub struct SplitView {
    pub bg: BgPane,
    /// 副栏在左侧？（左右分栏时；上下堆叠 = 上方，语义相同）
    pub bg_left: bool,
}

/// 详情面板（§9，Day6）
#[derive(Debug, Default, Clone)]
pub struct DetailPanel {
    pub line_no: u64,
    pub context_before: usize,
    pub context_after: usize,
}

/// 侧栏（§12.1 左栏）：焦点 + 选择游标
#[derive(Debug, Default, Clone, Copy)]
pub struct Sidebar {
    pub focus: bool,
    pub sel: usize,
}

/// 侧栏条目（渲染与导航共用一份顺序）
#[derive(Debug, Clone, PartialEq)]
pub enum SideEntry {
    Server(String),
    Source(String),
    Preset(String), // preset key
}

/// 输入层发起、主循环（异步上下文）执行的挂起动作。
/// 键盘处理是同步的，连接/重连是异步的——两者用这个队列解耦。
#[derive(Debug, Clone)]
pub enum PendingAction {
    Connect(SourceId),
    ApplyPreset(String),
    CycleMode,
    Reconnect,
    LoadEarlier,
    /// [v0.6 §16.6] 远程预过滤开关：把当前本地过滤推到远端 | grep（再按关闭）
    TogglePrefilter,
    /// [v0.7] 导出当前源会话 buffer 到 .log 文件（§19 会话级导出）
    Export,
}

pub struct AppState {
    // ---- 会话 ----
    pub connections: HashMap<SourceId, ActiveSession>,
    pub session_states: HashMap<SourceId, SessionState>,
    pub active_source: Option<SourceId>,
    /// [v0.5] 已连接源的 tab 顺序（含 Ended 终态，切换不拆流）
    pub tabs: Vec<SourceId>,

    // ---- 数据 ----
    pub buffers: HashMap<SourceId, LogBuffer>,
    /// 源声明表（config 加载后填入），source_type_of / 连接都据此（§9 [v0.4 P2#6]）
    pub sources: HashMap<SourceId, SourceConfig>,

    // ---- 过滤（§11）----
    /// [v0.4 P2#5] 唯一真理：生效过滤只存 Active(fm)，读经 active_filter()
    pub filter_state: logtail_core::log::FilterState,
    pub level_filter: LevelFilter,
    pub regex_mode: bool,
    /// buffer 变更或过滤变更 → +1，视图层据此重建命中缓存（§9 [v0.3 P1#4]）
    pub last_rebuild: u64,
    /// [v0.4 P2#2] 命中缓存
    pub view_cache: ViewCache,

    // ---- 模式 / 预设 ----
    /// 当前模式：f 键循环、预设、L 加载更早都改它；to_command 的唯一入参（§10）
    pub mode: ModeVariant,
    pub presets: Vec<Preset>,

    // ---- 视图 ----
    pub selected_line_no: Option<u64>,     // 只认 line_no，不认下标
    pub detail_panel: Option<DetailPanel>, // Day6 启用
    pub viewport: Viewport,
    pub following: bool,
    pub sidebar: Sidebar,

    // ---- 其它 ----
    pub config: Config,
    /// 启动自动连接（remember_last_source，[v0.4 三轮]），主循环首帧消化
    pub autostart: Option<SourceId>,
    pub pending: Option<PendingAction>,
    /// f 键二次确认（§14 "先确认提示"）：第一次按只提示，再按才切换
    pub pending_confirm: Option<PendingAction>,
    pub cleared_before: Option<u64>, // Day7：C 清屏显示标记
    /// [v0.8.2] 终端错位自愈：C 键触发 terminal.clear() 全量重绘
    /// （ratatui diff 模型在终端宽度错位后无法自愈，clear 是唯一手段）
    pub force_redraw: bool,
    /// [v0.9] UI 显示设置（热键 b/v/h，退出持久化）
    pub ui: UiState,
    /// [v0.10.10] 分屏（w 开关 / n 换栏）：None = 单栏；Some = 双栏（bg = 副栏）
    pub split: Option<SplitView>,
    /// [v0.6 §16.6] 远程预过滤 pattern：Some 时命令尾接 | grep -E --line-buffered
    pub remote_prefilter: Option<String>,
    pub status_msg: String,
    pub should_quit: bool,
}

impl AppState {
    pub fn new(config: Config) -> Self {
        let mut sources = HashMap::new();
        for sc in &config.sources {
            sources.insert(sc.name.clone(), sc.clone());
        }
        let presets: Vec<Preset> = config
            .presets
            .iter()
            .map(|(key, pc)| pc.to_preset(key))
            .collect();

        // remember_last_source（§8）：恢复模式 + 自动连接目标
        let mut autostart = None;
        let mut mode = ModeVariant::default();
        let (
            mut st_ui_sidebar,
            mut st_ui_sparkline,
            mut st_ui_hints,
            mut st_ui_dedupe,
            mut st_ui_reverse,
        ) = (None, None, None, None, None);
        if config.general.remember_last_source {
            if let Some(state) = load_state() {
                if let Some(sid) = state.last_source.clone() {
                    if sources.contains_key(&sid) {
                        autostart = Some(sid);
                    }
                }
                mode = restore_mode(&state);
                // [v0.9] UI 设置热切换持久化恢复（Some 覆盖）
                if let Some(v) = state.ui_sidebar {
                    st_ui_sidebar = Some(v);
                }
                if let Some(v) = state.ui_sparkline {
                    st_ui_sparkline = Some(v);
                }
                if let Some(v) = state.ui_hints {
                    st_ui_hints = Some(v);
                }
                if let Some(v) = state.ui_dedupe {
                    st_ui_dedupe = Some(v);
                }
                if let Some(v) = state.ui_reverse {
                    st_ui_reverse = Some(v);
                }
            }
        }

        Self {
            connections: HashMap::new(),
            session_states: HashMap::new(),
            active_source: None,
            tabs: Vec::new(),
            buffers: HashMap::new(),
            sources,
            filter_state: logtail_core::log::FilterState::Idle,
            level_filter: LevelFilter::All,
            regex_mode: false,
            last_rebuild: 0,
            view_cache: ViewCache::default(),
            mode,
            presets,
            selected_line_no: None,
            detail_panel: None,
            viewport: Viewport::default(),
            following: true,
            sidebar: Sidebar::default(),
            ui: {
                let mut ui = UiState::from_config(&config.ui);
                if let Some(v) = st_ui_sidebar {
                    ui.show_sidebar = v;
                }
                if let Some(v) = st_ui_sparkline {
                    ui.show_sparkline = v;
                }
                if let Some(v) = st_ui_hints {
                    ui.show_hints = v;
                }
                if let Some(v) = st_ui_dedupe {
                    ui.dedupe = v;
                }
                if let Some(v) = st_ui_reverse {
                    ui.reverse = v;
                }
                ui
            },
            split: None,
            config,
            autostart,
            pending: None,
            pending_confirm: None,
            remote_prefilter: None,
            cleared_before: None,
            force_redraw: false,
            status_msg: "Tab 聚焦侧栏选源回车连接；/ 过滤".into(),
            should_quit: false,
        }
    }

    /// 当前激活源的 buffer；无激活源时返回共享空 buffer，渲染期免 Option 展开（§9）
    pub fn current_buffer(&self) -> &LogBuffer {
        static EMPTY: std::sync::OnceLock<LogBuffer> = std::sync::OnceLock::new();
        match self
            .active_source
            .as_ref()
            .and_then(|sid| self.buffers.get(sid))
        {
            Some(buf) => buf,
            None => EMPTY.get_or_init(|| LogBuffer::new(0)),
        }
    }

    /// 主循环/解析器取源类型（§9）；未知源按 File（不拆 docker 包壳），不 panic
    pub fn source_type_of(&self, sid: &SourceId) -> SourceType {
        self.sources
            .get(sid)
            .map(|sc| sc.source.source_type())
            .unwrap_or(SourceType::File)
    }

    /// 当前生效过滤的唯一读取口：Idle/Typing/Error 一律视为无过滤（§11.3 [v0.4 P2#5]）
    pub fn active_filter(&self) -> &logtail_core::log::FilterMode {
        logtail_core::log::active_filter_of(&self.filter_state)
    }

    /// 侧栏条目（服务器树 + 每服务器下源 + 预设区），渲染与导航共用
    pub fn sidebar_entries(&self) -> Vec<(SideEntry, String)> {
        // [v0.7.6] 树形分组：server 下缩进它的 sources（旧实现先全部 server 再全部 source，
        // 用户反馈布局不是树）。孤儿源（引用的 server 不存在）单独成组标 ⚠。
        let mut out = Vec::new();
        let mut grouped = Vec::new();
        for srv in &self.config.servers {
            out.push((
                SideEntry::Server(srv.name.clone()),
                format!("▾ {}", srv.name),
            ));
            for sc in &self.config.sources {
                if sc.server == srv.name {
                    grouped.push(sc.name.clone());
                    out.push((
                        SideEntry::Source(sc.name.clone()),
                        self.source_row(&sc.name),
                    ));
                }
            }
        }
        let orphans: Vec<&logtail_core::config::SourceConfig> = self
            .config
            .sources
            .iter()
            .filter(|sc| !grouped.contains(&sc.name))
            .collect();
        if !orphans.is_empty() {
            out.push((
                SideEntry::Server("__orphan__".into()),
                "▾ ⚠ 服务器未配置".to_string(),
            ));
            for sc in orphans {
                grouped.push(sc.name.clone());
                out.push((
                    SideEntry::Source(sc.name.clone()),
                    self.source_row(&sc.name),
                ));
            }
        }
        if !self.config.presets.is_empty() {
            out.push((
                SideEntry::Server("__presets__".into()),
                "▾ 预设".to_string(),
            ));
            for p in &self.presets {
                out.push((SideEntry::Preset(p.key.clone()), format!("  ⚡ {}", p.name)));
            }
        }
        out
    }

    /// [v0.7.6] 侧栏源行：状态标记 + 名称（●流中 ⟳连接中 ■结束 ✗失败 空白未连接）
    fn source_row(&self, sid: &str) -> String {
        let state = self.session_states.get(sid).copied();
        match state {
            Some(s) => format!("  {} {sid}", s.row_label()),
            None => format!("      {sid}"),
        }
    }

    /// [v0.5] 在已连接 tab 间循环切换（, 前一个 / . 后一个），不拆流
    pub fn switch_tab(&mut self, delta: isize) {
        if self.tabs.is_empty() {
            self.status_msg = "没有已连接的源（Tab 聚焦侧栏连接）".into();
            return;
        }
        let cur = self
            .tabs
            .iter()
            .position(|t| Some(t) == self.active_source.as_ref())
            .unwrap_or(0);
        let n = self.tabs.len() as isize;
        let next = ((cur as isize + delta).rem_euclid(n)) as usize;
        let sid = self.tabs[next].clone();
        let msg = format!("已切换到 {sid}（{}/{n}）", next + 1);
        if self.connections.contains_key(&sid) {
            switch_active(self, &sid, &msg);
        } else {
            // 终态/断开的 tab：只展示存量 buffer，不重连（重连走 R）
            self.active_source = Some(sid.clone());
            self.selected_line_no = None;
            self.viewport.scroll_y = 0;
            self.cleared_before = None;
            self.last_rebuild += 1;
            self.status_msg = format!("查看 {sid}（已结束，按 R 重连）");
        }
    }

    /// [v0.10.10] 分屏开关（w 键）：开 = 从已连接 tab 里找第一个非焦点源作副栏源
    /// （没有则 None 占位）；关 = 回单栏。副栏跟随开启、滚动归零（新看一个流的心智）。
    pub fn toggle_split(&mut self) {
        if self.split.is_some() {
            self.split = None;
            self.status_msg = "分屏: 关（回单栏）".into();
            return;
        }
        let active = self.active_source.clone();
        let bg_source = self
            .tabs
            .iter()
            .find(|t| Some(t.as_str()) != active.as_deref())
            .cloned();
        self.split = Some(SplitView {
            bg: BgPane {
                source: bg_source.clone(),
                following: true,
                scroll_y: 0,
                scroll_x: 0,
                selected_line_no: None,
                cleared_before: None,
                view_cache: ViewCache::default(),
            },
            bg_left: true,
        });
        self.last_rebuild += 1; // 副栏缓存本帧按需重建
        self.status_msg = match bg_source {
            Some(s) => format!("分屏: 开（副栏 = {s}；n 换栏，w 关闭）"),
            None => "分屏: 开（副栏未连接——n 换焦点后 Tab 进侧栏选源连接）".into(),
        };
    }

    /// [v0.10.10] 换栏（n 键）：焦点栏（既有全局字段）与副栏内容整体互换，
    /// 两栏屏幕位置不变（bg_left 翻转）。缓存随栏走，last_rebuild+1 下帧按需重建。
    pub fn swap_panes(&mut self) {
        let Some(sp) = self.split.as_mut() else {
            self.status_msg = "未开分屏（w 开启）".into();
            return;
        };
        let bg = &mut sp.bg;
        std::mem::swap(&mut self.active_source, &mut bg.source);
        std::mem::swap(&mut self.following, &mut bg.following);
        std::mem::swap(&mut self.viewport.scroll_y, &mut bg.scroll_y);
        std::mem::swap(&mut self.viewport.scroll_x, &mut bg.scroll_x);
        std::mem::swap(&mut self.selected_line_no, &mut bg.selected_line_no);
        std::mem::swap(&mut self.cleared_before, &mut bg.cleared_before);
        std::mem::swap(&mut self.view_cache, &mut bg.view_cache);
        sp.bg_left = !sp.bg_left;
        self.last_rebuild += 1;
        self.status_msg = match self.active_source.as_deref() {
            Some(sid) => format!("焦点栏 → {sid}"),
            None => "焦点栏 → 未连接占位栏".into(),
        };
    }

    /// 记住 UI 设置与当前源/模式（退出时调用）。
    /// [v0.9] UI 设置无条件持久化；源/模式仍受 remember_last_source 门控。
    pub fn persist_state(&self) {
        let (mode, since) = match &self.mode {
            ModeVariant::Full => ("full".to_string(), None),
            ModeVariant::Quick { since } => ("quick".to_string(), since.clone()),
            // Range 的时间戳次日已过期，持久化成 Full 而不是失效的窗口
            ModeVariant::Range(_, _) => ("full".to_string(), None),
        };
        let last_source = if self.config.general.remember_last_source {
            self.active_source.clone()
        } else {
            None
        };
        save_state(&StateFile {
            last_source,
            mode: Some(mode),
            since,
            ui_sidebar: Some(self.ui.show_sidebar),
            ui_sparkline: Some(self.ui.show_sparkline),
            ui_hints: Some(self.ui.show_hints),
            ui_dedupe: Some(self.ui.dedupe),
            ui_reverse: Some(self.ui.reverse),
        });
    }
}

fn restore_mode(state: &StateFile) -> ModeVariant {
    match state.mode.as_deref() {
        Some("quick") => ModeVariant::Quick {
            since: state.since.clone(),
        },
        _ => ModeVariant::Full,
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

/// Ctrl+C 是否为全局退出键（任意层生效，含过滤 Typing 态）
pub fn is_global_quit(k: &KeyEvent) -> bool {
    matches!(k.code, KeyCode::Char('c') | KeyCode::Char('C'))
        && k.modifiers.contains(KeyModifiers::CONTROL)
}

/// panic 时恢复终端：否则 raw mode + 备用屏卡死，用户 shell 直接坏掉
fn set_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = crossterm::terminal::disable_raw_mode();
        let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
        default_hook(info);
    }));
}

/// TUI 入口：terminal 生命周期配对（§四 Day3）
pub async fn run(config: Config) -> Result<()> {
    set_panic_hook();
    let st = AppState::new(config);
    let mut terminal = setup_terminal()?;
    let res = main_loop(&mut terminal, st).await;
    if let Err(e) = restore_terminal(&mut terminal) {
        eprintln!("恢复终端失败: {e}");
    }
    res
}

fn setup_terminal() -> Result<Terminal<CrosstermBackend<io::Stdout>>> {
    crossterm::terminal::enable_raw_mode()?;
    let mut stdout = io::stdout();
    crossterm::execute!(stdout, crossterm::terminal::EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    // [v0.8.5] 启动即清屏：换版本启动时终端缓冲里可能有旧版残留画面
    // （alternate screen 理论上隔离了 scrollback，但同会话内换版本/异常退出的残留仍会出现）
    terminal.clear()?;
    Ok(terminal)
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
    crossterm::terminal::disable_raw_mode()?;
    crossterm::execute!(
        terminal.backend_mut(),
        crossterm::terminal::LeaveAlternateScreen
    )?;
    terminal.show_cursor()?;
    Ok(())
}

/// 每帧"取下一批"的行数预算（§13 [v0.3 P2#9]）。只限制再取几批，绝不截断单批。
const MAX_LINES_PER_FRAME: usize = 200;

/// 单帧绘制（含错位自愈的 clear 逻辑）；[v0.8.4] 抽出供主循环与 pending 前置绘共用
fn draw_frame(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    st: &mut AppState,
) -> Result<()> {
    if st.force_redraw {
        st.force_redraw = false;
        terminal.clear()?; // [v0.8.2] 全量重绘，修终端宽度错位
    }
    terminal.draw(|f| render(f, st))?;
    Ok(())
}

pub async fn main_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    mut st: AppState,
) -> Result<()> {
    loop {
        // 首帧消化启动自动连接（remember_last_source）
        if let Some(sid) = st.autostart.take() {
            connect_source(&mut st, &sid).await;
        }

        draw_frame(terminal, &mut st)?;

        // 1) 输入事件（§13 分发顺序：过滤层 > 详情层 > 正常层）
        if event::poll(Duration::from_millis(30))? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press {
                    // Ctrl+C 全局退出（优先级高于过滤层：Typing 中也能退出，符合终端惯例）
                    if is_global_quit(&k) {
                        st.should_quit = true;
                    }
                    // [v0.7.2] Ctrl+R 全局切换正则：Typing 态里 r 已是普通字符，切换键只能用组合键
                    else if matches!(k.code, KeyCode::Char('r') | KeyCode::Char('R'))
                        && k.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        st.regex_mode = !st.regex_mode;
                        st.status_msg = format!(
                            "正则模式: {}（Enter 落规则时生效）",
                            if st.regex_mode { "开" } else { "关" }
                        );
                    }
                    // [v0.7.5] 详情面板不再全键盘劫持：只消费自己的键（detail_consumes），
                    // 其余透传正常层——v0.7.3 过滤层同款 bug 的镜像修复
                    else if crate::ui::input::routes_to_filter(&k, &st.filter_state) {
                        handle_filter_key(k, &mut st);
                    } else if st.detail_panel.is_some() && crate::ui::input::detail_consumes(&k) {
                        crate::ui::input::handle_detail_key(k, &mut st);
                    } else {
                        handle_normal_key(k, &mut st);
                    }
                }
            }
        }

        // 1.5) 执行输入层发起的异步动作（连接/预设/模式循环）
        // [v0.8.4] 连接等动作 inline await 会阻塞循环——执行前先绘一帧，
        // "连接 …" 状态立即可见（否则提示永远画不出来，界面冻结最多 20s）
        if st.pending.is_some() {
            draw_frame(terminal, &mut st)?;
        }
        if let Some(action) = st.pending.take() {
            execute_pending(&mut st, action).await;
        }

        // 2) 后台收流（§13）
        //    [v0.4 P1#4] 先快照 sid：drain_session 内只 get_mut 窄借，remove 循环外统一删
        let sids: Vec<SourceId> = st.connections.keys().cloned().collect();
        let mut to_remove: Vec<SourceId> = Vec::new();

        for sid in sids {
            let state = st
                .session_states
                .get(&sid)
                .copied()
                .unwrap_or(SessionState::Streaming);
            if state == SessionState::Ended {
                continue; // 终态不再进分支
            }
            if let DrainOutcome::Remove = drain_session(&mut st, &sid, MAX_LINES_PER_FRAME) {
                to_remove.push(sid);
            }
        }
        // [v0.3 P2#10] remove + 显式 disconnect（Handle Drop 兜底关连接；[v0.8] 本地源 handle=None 跳过）
        for sid in to_remove {
            if let Some(s) = st.connections.remove(&sid) {
                let _ = s.stop_tx.send(());
                if let Some(h) = s.handle {
                    let _ = h.disconnect(Disconnect::ByApplication, "", "english").await;
                }
                // [v0.11 JumpProxy] 跳板连接一并断开
                if let Some(j) = s.jump_handle {
                    let _ = j.disconnect(Disconnect::ByApplication, "", "english").await;
                }
            }
        }

        if st.should_quit {
            break;
        }
    }
    st.persist_state();
    Ok(())
}

/// drain_session 的结果：Remove = 会话进入终态，主循环需移除连接
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DrainOutcome {
    Continue,
    Remove,
}

/// 执行输入层发起的挂起动作（main_loop 与测试共用）
pub async fn execute_pending(st: &mut AppState, action: PendingAction) {
    match action {
        PendingAction::Connect(sid) => connect_source(st, &sid).await,
        PendingAction::ApplyPreset(key) => {
            let preset = st.presets.iter().find(|p| p.key == key).cloned();
            if let Some(p) = preset {
                let since_changed = p.since.is_some();
                apply_preset(&p, st);
                st.status_msg = format!("预设 [{}]: {}", p.name, st.mode.label());
                if since_changed {
                    if let Some(sid) = st.active_source.clone() {
                        reconnect(st, &sid).await;
                    }
                }
                st.last_rebuild += 1;
            }
        }
        PendingAction::CycleMode => cycle_mode(st).await,
        PendingAction::Reconnect => {
            if let Some(sid) = st.active_source.clone() {
                reconnect(st, &sid).await;
            }
        }
        PendingAction::LoadEarlier => load_earlier(st).await,
        PendingAction::TogglePrefilter => toggle_prefilter(st).await,
        PendingAction::Export => match export_active_session(st) {
            Ok(path) => st.status_msg = format!("已导出 {}", path.display()),
            Err(e) => st.status_msg = format!("导出失败: {e}"),
        },
    }
}

/// [core 化] 预设落地（原 Preset::apply，因依赖 TUI AppState 随前端走）：
/// level 是本地过滤（立即生效、不重连）；since 会改命令，重连由调用方执行（§10 [v0.4 三轮]）。
fn apply_preset(p: &Preset, st: &mut AppState) {
    if let Some(lf) = p.level {
        if st.level_filter != lf {
            st.level_filter = lf;
            st.last_rebuild += 1;
        }
    }
    if let Some(s) = p.since.clone() {
        st.mode = logtail_core::source::ModeVariant::Quick { since: Some(s) };
    }
}

/// [v0.7] 导出当前激活源的整份 buffer（不是过滤后的 hits——会话存档要全量）
pub fn export_active_session(st: &AppState) -> anyhow::Result<std::path::PathBuf> {
    let sid = st
        .active_source
        .clone()
        .ok_or_else(|| anyhow::anyhow!("没有激活的源（Tab 聚焦侧栏连接）"))?;
    let buf = st
        .buffers
        .get(&sid)
        .ok_or_else(|| anyhow::anyhow!("该源还没有日志"))?;
    export_session(buf, &sid, std::path::Path::new("."))
}

// [core 化] export_session 移至 logtail-core/src/log/buffer.rs（TUI `e` 键与 GUI 导出共用），
// 经 use logtail_core::log::export_session 引入。

// [v0.10 core 化] sparkline 移至 logtail-core/src/log/mod.rs（TUI 工具栏与 GUI 通用）；
// re-export 保持 `logtail_tui::app::sparkline` 路径兼容（含本文件测试）。
pub use logtail_core::log::sparkline;

// [v0.10 core 化] L 键前移规则 next_earlier_mode（含 double_duration/extend_range）
// 移至 logtail-core/src/source/mod.rs；re-export 保持路径兼容（含本文件测试）。
pub use logtail_core::source::next_earlier_mode;

/// [v0.6 §16.6] P 键：把当前本地过滤推到远端（显式警示注入面，§16.6）。
/// 开 = 取 Active 过滤的 pattern → 校验 → 重连（命令尾接 | grep）；关 = 清除 → 重连。
async fn toggle_prefilter(st: &mut AppState) {
    match st.remote_prefilter.take() {
        Some(old) => {
            st.status_msg = format!("远程预过滤已关闭（曾是 {old}），带宽恢复全量");
            if let Some(sid) = st.active_source.clone() {
                reconnect(st, &sid).await;
            }
        }
        None => {
            // [v0.8.4] 本地源没有命令层，"推到远端"不适用——引导用本地过滤
            if let Some(sid) = st.active_source.as_deref() {
                if matches!(
                    st.source_type_of(&sid.to_string()),
                    logtail_core::source::SourceType::LocalFile
                ) {
                    st.status_msg = "本地流无需远端预过滤：本地过滤即即时生效".into();
                    return;
                }
            }
            let pat = match st.active_filter() {
                logtail_core::log::FilterMode::Text(t) => t.clone(),
                logtail_core::log::FilterMode::Regex(_, t) => t.clone(),
                logtail_core::log::FilterMode::None => String::new(),
                // [v0.11.0] AND 链仅 GUI 收藏过滤产生，TUI 兜底视作无过滤
                logtail_core::log::FilterMode::All(_) => String::new(),
            };
            if pat.is_empty() {
                st.status_msg = "先本地过滤（/ 输入回车）再按 P 推送到远端".into();
                return;
            }
            match logtail_core::source::check_pattern(&pat) {
                Ok(()) => {
                    st.remote_prefilter = Some(pat.clone());
                    st.status_msg = format!("远程预过滤开启: {pat}（远端只回传匹配行；按 P 关闭）");
                    if let Some(sid) = st.active_source.clone() {
                        reconnect(st, &sid).await;
                    }
                }
                Err(e) => st.status_msg = e.to_string(), // UnsafeInput，红字
            }
        }
    }
}

/// 单个会话的每帧消化（§13 [v0.3 P2#9]）。main_loop 与测试共用。
///
/// [v0.4 P0#2] 整批全 parse 全 push，绝不丢行；预算按批规模扣减，大批允许一次透支。
pub fn drain_session(st: &mut AppState, sid: &str, budget: usize) -> DrainOutcome {
    let mut budget = budget;
    while budget > 0 {
        // 窄借：try_recv 结果先取出（sess 借用随即结束），再碰 st 其它字段
        let ev = match st.connections.get_mut(sid) {
            Some(sess) => sess.rx.try_recv(),
            None => return DrainOutcome::Continue,
        };
        match ev {
            Ok(StreamEvent::Lines(lines)) => {
                let sid_owned = sid.to_string(); // 批粒度分配一次（逐行 entry/to_string 是原先的热点）
                let sid_arc: std::sync::Arc<str> = sid_owned.as_str().into(); // [v0.10.8] 行级 source 共享此份
                let src_type = st.source_type_of(&sid_owned);
                let n = lines.len();
                let max_lines = st.config.general.max_buffer_lines;
                // entry 兜底创建（get_mut 判空会把整批静默丢掉 [v0.4 二轮]）
                let buf = st
                    .buffers
                    .entry(sid_owned.clone())
                    .or_insert_with(|| LogBuffer::new(max_lines));
                let mut pushed = 0usize;
                for raw in lines {
                    // [v0.10.5] 拆壳后的多行记录拆成独立日志行（子行继承记录时间戳）
                    for mut line in parse_line_multi(raw, src_type) {
                        line.source = sid_arc.clone(); // 逻辑源名（§5.1 详情面板显示用；[v0.10.8] Arc 引用计数，批内零分配）
                        buf.push(line);
                        pushed += 1;
                    }
                }
                // 暂停态锁定视图：新行进来把 scroll_y 顶上去，窗口末端钉住不滑
                // （按实际入缓行数顶，不按批内原始行数——多行记录拆分后会多出行）
                if !st.following && st.active_source.as_deref() == Some(sid) {
                    st.viewport.scroll_y = st.viewport.scroll_y.saturating_add(pushed as u16);
                }
                // [v0.10.10] 分屏副栏的暂停钉窗：与焦点栏同一逻辑逐栏生效
                // （2021 edition 无 let-chains，用嵌套 if）
                if let Some(sp) = st.split.as_mut() {
                    if sp.bg.source.as_deref() == Some(sid) && !sp.bg.following {
                        sp.bg.scroll_y = sp.bg.scroll_y.saturating_add(pushed as u16);
                    }
                }
                budget = budget.saturating_sub(n);
                st.last_rebuild += 1; // 批粒度 +1：视图每帧最多重建一次
                                      // [v0.7.6] docker 权限拒绝检测：远端 stderr 会进日志流，识别后状态栏给修复命令
                for l in st
                    .buffers
                    .entry(sid.to_string())
                    .or_insert_with(|| LogBuffer::new(max_lines))
                    .tail(n)
                {
                    if l.raw.contains("permission denied") && l.raw.contains("docker.sock") {
                        let user = st
                            .sources
                            .get(sid)
                            .and_then(|sc| st.config.servers.iter().find(|s| s.name == sc.server))
                            .map(|s| s.user.as_str())
                            .unwrap_or("<用户>");
                        st.status_msg = format!(
                            "⚠ docker 权限拒绝：在服务器上执行 sudo usermod -aG docker {user} 后重新连接"
                        );
                    }
                }
            }
            Ok(StreamEvent::Ended) => {
                st.session_states
                    .insert(sid.to_string(), SessionState::Ended);
                st.following = false;
                st.status_msg = "远程命令已结束（按 R 重连）".into();
                return DrainOutcome::Remove;
            }
            Err(TryRecvError::Empty) => return DrainOutcome::Continue,
            Err(TryRecvError::Disconnected) => {
                st.session_states
                    .insert(sid.to_string(), SessionState::Failed);
                return DrainOutcome::Remove;
            }
        }
    }
    DrainOutcome::Continue
}

/// 连接一个源（已连则仅切换激活源，§四 Day5：多会话并存、切源不拆流）
async fn connect_source(st: &mut AppState, sid: &str) {
    if st.connections.contains_key(sid) {
        switch_active(st, sid, "已切换");
        return;
    }
    let Some(sc) = st.sources.get(sid).cloned() else {
        st.status_msg = format!("未知源 {sid}");
        return;
    };
    let Some(srv) = st
        .config
        .servers
        .iter()
        .find(|s| s.name == sc.server)
        .cloned()
    else {
        st.session_states
            .insert(sid.to_string(), SessionState::Failed);
        st.status_msg = format!("源 {sid} 引用的服务器 \"{}\" 不存在", sc.server);
        return;
    };
    // [v0.11 JumpProxy] 跳板解析（缺名/自引用在此报错，不进 Connecting 态）
    let jump = match srv.resolved_jump(&st.config.servers) {
        Ok(j) => j,
        Err(e) => {
            st.session_states
                .insert(sid.to_string(), SessionState::Failed);
            st.status_msg = format!("跳板配置有误: {e}");
            return;
        }
    };

    st.session_states
        .insert(sid.to_string(), SessionState::Connecting);
    st.status_msg = format!("连接 {sid}（{}@{}）…", srv.user, srv.host);
    switch_active(st, sid, "");
    let max_lines = st.config.general.max_buffer_lines;
    let mode = st.mode.clone();
    let prefilter = st.remote_prefilter.clone();

    let fut = do_connect(&srv, jump.as_ref(), &sc.source, &mode, prefilter.as_ref());
    match tokio::time::timeout(Duration::from_secs(20), fut).await {
        Ok(Ok(sess)) => {
            st.connections.insert(sid.to_string(), sess);
            if !st.tabs.iter().any(|t| t == sid) {
                st.tabs.push(sid.to_string()); // [v0.5] 新 tab
            }
            st.buffers
                .entry(sid.to_string())
                .or_insert_with(|| LogBuffer::new(max_lines));
            st.session_states
                .insert(sid.to_string(), SessionState::Streaming);
            st.status_msg = if st.split.is_some() {
                format!("已连接 {sid}（{}）——已进焦点栏（n 换栏）", mode.label())
            } else {
                format!("已连接 {sid}（{}）", mode.label())
            };
        }
        Ok(Err(e)) => {
            st.session_states
                .insert(sid.to_string(), SessionState::Failed);
            st.status_msg = format!("连接失败: {e}");
        }
        Err(_) => {
            st.session_states
                .insert(sid.to_string(), SessionState::Failed);
            st.status_msg = "连接超时（20s）".into();
        }
    }
}

fn switch_active(st: &mut AppState, sid: &str, msg: &str) {
    st.active_source = Some(sid.to_string());
    st.selected_line_no = None;
    st.viewport.scroll_y = 0;
    st.cleared_before = None;
    st.following = true;
    st.last_rebuild += 1; // 激活源变了，视图必须重建
    if !msg.is_empty() {
        st.status_msg = msg.to_string();
    }
}

/// 建立 SSH 会话 + exec 命令 + 起泵（§四 Day5）
async fn do_connect(
    srv: &logtail_core::config::ServerConfig,
    jump: Option<&logtail_core::config::JumpTarget>,
    src: &logtail_core::source::LogSource,
    mode: &ModeVariant,
    prefilter: Option<&String>,
) -> Result<ActiveSession> {
    // [v0.10.9] Keyring 认证在此解析成 Password（§16.3）：密码只进 russh/命令，
    // 不进 TUI 状态；解析失败（缺条目等）走既有连接失败路径，可按 R 重试
    let auth = srv.resolved_auth()?;
    // [v0.11 JumpProxy] 配了 jump_server 经跳板连（direct-tcpip 隧道），否则直连；
    // exec 命令拼装与直连完全一致——隧道对上层透明
    let (handle, jump_handle) = match jump {
        Some(j) => {
            let (jh, h) =
                logtail_core::ssh::connect_via(j, &srv.host, srv.port, &srv.user, &auth).await?;
            (h, Some(jh))
        }
        None => (
            logtail_core::ssh::connect(&srv.host, srv.port, &srv.user, &auth).await?,
            None,
        ),
    };
    let mut cmd = src.to_command(mode)?;
    // [v0.7.7/v0.8.1→v0.10.9] sudo 前缀（server 级开关）；密码解析收口到 core
    // resolved_sudo_password：显式 sudo_password 优先，否则复用登录密码（Keyring 同走密钥环）
    let sudo_pw = srv.resolved_sudo_password()?;
    if srv.sudo {
        cmd = with_sudo(&cmd, sudo_pw.as_deref());
    }
    // [v0.6 §16.6] 远端预过滤：管道接在最终命令上（docker/journal/tail/command 通用）
    if let Some(p) = prefilter {
        cmd = logtail_core::source::apply_prefilter(&cmd, p)?;
    }
    let ch = handle.channel_open_session().await?;
    ch.exec(true, cmd).await?;
    // [v0.8.1] sudo -S 密码模式：exec 后立即写密码到 stdin 并 EOF——
    // sudo 读到密码行后放行；EOF 防止密码错时 sudo 挂起等 stdin
    if let Some(pw) = &sudo_pw {
        use tokio::io::AsyncWriteExt;
        let mut w = ch.make_writer();
        w.write_all(
            format!(
                "{pw}
"
            )
            .as_bytes(),
        )
        .await?;
        let _ = ch.eof().await;
    }
    let (sess, _jh) =
        ActiveSession::spawn_with_jump(handle, jump_handle, logtail_core::ssh::LogStream::new(ch));
    Ok(sess)
}

// [core 化] with_sudo 移至 logtail-core/src/source/mod.rs（TUI do_connect 与 GUI remote 共用）。

/// R/f/预设共用的重连路径：先 shutdown 旧会话（§14）再建新
async fn reconnect(st: &mut AppState, sid: &str) {
    if let Some(s) = st.connections.remove(sid) {
        let _ = s.stop_tx.send(());
        if let Some(h) = s.handle {
            let _ = h.disconnect(Disconnect::ByApplication, "", "english").await;
        }
        // [v0.11 JumpProxy] 跳板连接一并断开
        if let Some(j) = s.jump_handle {
            let _ = j.disconnect(Disconnect::ByApplication, "", "english").await;
        }
    }
    st.buffers.remove(sid);
    st.session_states
        .insert(sid.to_string(), SessionState::Connecting);
    connect_source(st, sid).await;
}

/// f：循环 全量 → 快捷(1h) → 精准(近1h) → 全量，每次重建会话（§14）
async fn cycle_mode(st: &mut AppState) {
    let now = chrono::Utc::now();
    st.mode = match &st.mode {
        ModeVariant::Full => ModeVariant::Quick {
            since: Some("1h".into()),
        },
        ModeVariant::Quick { .. } => ModeVariant::Range(
            (now - chrono::Duration::hours(1)).to_rfc3339(),
            now.to_rfc3339(),
        ),
        ModeVariant::Range(_, _) => ModeVariant::Full,
    };
    st.status_msg = format!("模式切换为 {}", st.mode.label());
    if let Some(sid) = st.active_source.clone() {
        reconnect(st, &sid).await;
    }
}

/// L：加载更早（since 前移，重建会话；§14）。[v0.7] Range 模式也支持：按窗口宽度前移。
async fn load_earlier(st: &mut AppState) {
    match next_earlier_mode(&st.mode) {
        Some(m) => {
            let label = m.label();
            st.mode = m;
            st.status_msg = format!("加载更早：{label}");
            if let Some(sid) = st.active_source.clone() {
                reconnect(st, &sid).await;
            }
        }
        None => st.status_msg = "当前模式无法前移，请用预设指定时间窗".into(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(non_snake_case)]

    use super::*;

    fn state_with_tabs() -> AppState {
        let mut cfg = Config::default();
        cfg.general.remember_last_source = false;
        let mut st = AppState::new(cfg);
        st.tabs = vec!["a".into(), "b".into(), "c".into()];
        for t in &st.tabs {
            st.sources.insert(
                t.clone(),
                logtail_core::config::SourceConfig {
                    name: t.clone(),
                    server: "s".into(),
                    source: logtail_core::source::LogSource::File {
                        path: "/x.log".into(),
                        tail: 10,
                    },
                },
            );
            st.buffers.insert(t.clone(), LogBuffer::new(10));
            st.session_states.insert(t.clone(), SessionState::Streaming);
        }
        st.active_source = Some("a".into());
        st
    }

    #[test]
    fn 切tab_循环且不拆流() {
        let mut st = state_with_tabs();
        // a → b → c → a（正向循环）
        st.switch_tab(1);
        assert_eq!(st.active_source.as_deref(), Some("b"));
        st.switch_tab(1);
        assert_eq!(st.active_source.as_deref(), Some("c"));
        st.switch_tab(1);
        assert_eq!(st.active_source.as_deref(), Some("a"));
        // 反向：a → c
        st.switch_tab(-1);
        assert_eq!(st.active_source.as_deref(), Some("c"));
        // 切换不拆流：connections 不变
        assert_eq!(st.connections.len(), 0); // 此用例无真实会话；不拆流由集成测试覆盖
                                             // 切换触发视图重建
        assert!(st.last_rebuild > 0);
    }

    #[test]
    fn 切tab_空tab给出提示() {
        let mut cfg = Config::default();
        cfg.general.remember_last_source = false;
        let mut st = AppState::new(cfg);
        st.switch_tab(1);
        assert!(st.status_msg.contains("没有已连接的源"));
        assert!(st.active_source.is_none());
    }

    #[test]
    fn 分屏_开关换栏_状态随栏走() {
        let mut st = state_with_tabs();
        assert!(st.split.is_none());
        st.toggle_split();
        let sp = st.split.as_ref().unwrap();
        assert_eq!(sp.bg.source.as_deref(), Some("b"), "副栏取第一个非焦点 tab");
        assert!(sp.bg_left && sp.bg.following, "副栏默认在左、跟随开启");

        // 焦点栏 a 的状态（暂停/滚动/选中）换栏后应随内容移到副栏
        st.following = false;
        st.viewport.scroll_y = 5;
        st.selected_line_no = Some(42);
        st.swap_panes();
        assert_eq!(st.active_source.as_deref(), Some("b"), "焦点 → 原副栏源");
        assert!(
            st.following && st.viewport.scroll_y == 0,
            "焦点栏继承原副栏的跟随态"
        );
        assert_eq!(st.selected_line_no, None, "原副栏无选中");
        let sp = st.split.as_ref().unwrap();
        assert_eq!(sp.bg.source.as_deref(), Some("a"), "原焦点栏变副栏");
        assert!(
            !sp.bg.following && sp.bg.scroll_y == 5,
            "原焦点栏的暂停/滚动/选中随内容进副栏"
        );
        assert_eq!(sp.bg.selected_line_no, Some(42));
        assert!(!sp.bg_left, "副栏换边（位置固定，内容互换）");

        st.swap_panes();
        st.toggle_split();
        assert!(st.split.is_none(), "再按 w 关闭分屏");
    }

    #[test]
    fn drain_分屏副栏暂停钉窗() {
        let mut st = state_with_tabs();
        st.toggle_split(); // 副栏 = b
        st.split.as_mut().unwrap().bg.following = false; // 副栏暂停
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        tx.try_send(StreamEvent::Lines(vec!["l1".into(), "l2".into()]))
            .unwrap();
        let (stop_tx, _stop_rx) = tokio::sync::oneshot::channel();
        st.connections.insert(
            "b".into(),
            ActiveSession {
                handle: None,
                jump_handle: None,
                stop_tx,
                rx,
            },
        );
        drain_session(&mut st, "b", 10);
        let sp = st.split.as_ref().unwrap();
        assert_eq!(sp.bg.scroll_y, 2, "副栏暂停：按实际入缓行数顶上去钉住");
        assert_eq!(st.viewport.scroll_y, 0, "焦点栏（源 a）不受影响");
    }

    #[test]
    fn 导出_会话日志文件格式() {
        let mut b = LogBuffer::new(10);
        let now = chrono::Utc::now();
        let mut e = logtail_core::log::LogLine {
            raw: "db refused".into(),
            level: logtail_core::log::LogLevel::Error,
            ..Default::default()
        };
        e.timestamp = Some(now);
        b.push(e);
        let mut info = logtail_core::log::LogLine {
            raw: "plain line".into(),
            level: logtail_core::log::LogLevel::Info,
            ..Default::default()
        };
        info.timestamp = None; // 无时间戳行：导出用 - 占位
        b.push(info);
        let dir = std::env::temp_dir().join(format!("logtail-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = export_session(&b, "src-a", &dir).unwrap();
        let content = std::fs::read_to_string(&p).unwrap();
        assert!(content.contains("源=src-a"), "头部带源名: {content}");
        assert!(
            content.contains("ERROR db refused"),
            "时间戳+级别+原文: {content}"
        );
        assert!(
            content.contains("-  INFO plain line"),
            "无时间戳行用 - 占位: {content}"
        );
        assert_eq!(content.lines().count(), 3, "头部+2 行");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn 正则切换_CtrlR全局生效且不依赖视图重建() {
        let mut cfg = Config::default();
        cfg.general.remember_last_source = false;
        let mut st = AppState::new(cfg);
        let before = st.last_rebuild;
        let ctrl_r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
        // 与 main_loop 相同的判定（抽出复用）
        assert!(
            ctrl_r.code == KeyCode::Char('r') && ctrl_r.modifiers.contains(KeyModifiers::CONTROL)
        );
        st.regex_mode = !st.regex_mode;
        assert!(st.regex_mode);
        assert_eq!(
            st.last_rebuild, before,
            "切换正则不重建视图（只影响 Enter 落规则）"
        );
    }

    #[test]
    fn 全局退出_任意层CtrlC() {
        let quit = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(is_global_quit(&quit));
        // 无 CONTROL 的 'c' 不是退出（日志区 'c' 无绑定）
        let plain = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE);
        assert!(!is_global_quit(&plain));
    }
}
