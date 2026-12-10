//! 通用文本查找 / 替换组件
//!
//! 常用文件编辑器、JSON 编辑器、文本对比、临时笔记与 SSH 终端共用同一套
//! 文本扫描、命中缓存、查找栏与命中高亮逻辑：
//!
//! - [`MatchRange`] / [`find_all`] / [`replace_all`]：纯文本扫描与替换；
//! - [`FindState`]：查找栏状态与命中缓存（文本变化时按需重算）；
//! - [`show_find_bar`]：统一的查找栏 UI，插件通过 [`FindBarConfig`] 控制是否显示替换区；
//! - [`paint_matches`] / [`apply_pending_selection`] / [`scroll_to_current`]：与 egui `TextEdit` 的集成；
//! - [`handle_find_shortcut`]：处理与 app 级「聚焦插件搜索框」共用的 `Ctrl+F`。
//!
//! 查找按字符比较、可区分大小写（ASCII 走 `eq_ignore_ascii_case` 快路径，
//! 其余按 `to_lowercase` 折叠）；命中同时给出字节区间（文本切片 / 替换）与
//! 字符区间（egui 选区按字符下标计算）。

use egui::text::CCursor;
use egui::{Color32, Context, Id, Pos2, Rect, Ui};

/// 单帧最多绘制的高亮命中数量（极端情况下避免绘制过多矩形）
pub const MAX_HIGHLIGHTED_MATCHES: usize = 1000;

/// 一次查找命中的位置（同时给出字节与字符区间）
///
/// 字节区间用于文本切片，字符区间用于设置编辑器光标（`CCursor` 按字符计数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchRange {
    /// 起始字节偏移
    pub start_byte: usize,
    /// 结束字节偏移（不含）
    pub end_byte: usize,
    /// 起始字符下标
    pub start_char: usize,
    /// 结束字符下标（不含）
    pub end_char: usize,
}

/// 判断 `byte` 处是否匹配 `query`，返回命中的结束字节偏移
///
/// `byte` 必须是字符边界（调用方均来自 `char_indices()` 或既有命中位置）。
fn match_at(text: &str, byte: usize, query_chars: &[char], match_case: bool) -> Option<usize> {
    let mut end = byte;
    let mut chars = text[byte..].chars();

    for expected in query_chars {
        let actual = chars.next()?;
        let equal = if match_case {
            actual == *expected
        } else if actual.is_ascii() && expected.is_ascii() {
            // ASCII 快路径：避免每字符两次 to_lowercase 折叠（大文本查找会明显变慢）
            actual.eq_ignore_ascii_case(expected)
        } else {
            actual.to_lowercase().eq(expected.to_lowercase())
        };
        if !equal {
            return None;
        }
        end += actual.len_utf8();
    }

    Some(end)
}

/// 收集文本中的全部命中（按出现顺序，不重叠）
///
/// 查找栏需要「匹配总数」与「高亮所有匹配」，因此一次扫描出全部命中并缓存；
/// 命中区间与 [`match_at`] 使用同一套比较规则，保证与替换行为一致。
///
/// 字符下标在扫描过程中递推得到（`char_index`）：若对每个命中回头执行
/// `text[..byte].chars().count()`，复杂度会退化为 O(命中数 × 文本长度)，
/// 在 2 MB 文本 + 单字符查询下会造成秒级卡顿。
pub fn find_all(text: &str, query: &str, match_case: bool) -> Vec<MatchRange> {
    if query.is_empty() {
        return Vec::new();
    }
    let query_chars: Vec<char> = query.chars().collect();
    let mut matches = Vec::new();
    let mut cursor = 0;

    for (char_index, (byte, _)) in text.char_indices().enumerate() {
        if byte >= cursor
            && let Some(end) = match_at(text, byte, &query_chars, match_case)
        {
            matches.push(MatchRange {
                start_byte: byte,
                end_byte: end,
                start_char: char_index,
                // 一次命中恰好覆盖查询的字符数
                end_char: char_index + query_chars.len(),
            });
            cursor = end;
        }
    }

    matches
}

/// 全部替换（不重叠），返回新文本与替换次数
pub fn replace_all(
    text: &str,
    query: &str,
    replacement: &str,
    match_case: bool,
) -> (String, usize) {
    if query.is_empty() {
        return (text.to_string(), 0);
    }
    let query_chars: Vec<char> = query.chars().collect();
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut count = 0;

    for (byte, _) in text.char_indices() {
        if byte < cursor {
            continue;
        }
        if let Some(end) = match_at(text, byte, &query_chars, match_case) {
            result.push_str(&text[cursor..byte]);
            result.push_str(replacement);
            cursor = end;
            count += 1;
        }
    }

    result.push_str(&text[cursor..]);
    (result, count)
}

/// 判断一段文本是否与查找内容完全一致
pub fn matches_query(slice: &str, query: &str, match_case: bool) -> bool {
    let query_chars: Vec<char> = query.chars().collect();
    match_at(slice, 0, &query_chars, match_case) == Some(slice.len())
}

/// 计算字节偏移所在的行号（从 1 开始）
///
/// 偏移不是字符边界或超出文本长度时按文本末尾处理，不会 panic。
pub fn line_number(text: &str, byte: usize) -> usize {
    let end = byte.min(text.len());
    let prefix = text.get(..end).unwrap_or(text);
    prefix.matches('\n').count() + 1
}

/// 命中高亮的底色
///
/// 用低透明度底色 + 描边：高亮叠在语法着色文字之上，
/// 底色太实（或用预乘 alpha 传非预乘分量）都会把正文压得看不清。
pub fn highlight_fill(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgba_unmultiplied(0xE0, 0xC0, 0x40, 0x38)
    } else {
        Color32::from_rgba_unmultiplied(0xB0, 0x7A, 0x00, 0x2E)
    }
}

/// 命中高亮的描边（低透明度底色下依然能一眼看到命中范围）
pub fn highlight_stroke(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(0xE0, 0xC0, 0x40)
    } else {
        Color32::from_rgb(0xA0, 0x6A, 0x00)
    }
}

/// 非当前命中项的底色（比当前项更淡，用于「高亮所有匹配」）
pub fn other_fill(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgba_unmultiplied(0xE0, 0xC0, 0x40, 0x1F)
    } else {
        Color32::from_rgba_unmultiplied(0xB0, 0x7A, 0x00, 0x1A)
    }
}

/// 命中区间在当前布局中的矩形（与光标定位共用同一套字符下标）
pub fn match_rect(galley: &egui::Galley, range: MatchRange) -> Rect {
    let start = galley.pos_from_ccursor(CCursor::new(range.start_char));
    let end = galley.pos_from_ccursor(CCursor::new(range.end_char));

    start.union(end)
}

/// 绘制全部命中（其他匹配淡色，当前匹配浓色 + 描边）
///
/// `origin` 为文本内容左上角：`TextEdit::show` 返回的 `response.rect` 已是内框，
/// 可直接用 `galley_pos` / `response.rect.min`，不要再叠加 `margin`。
///
/// 命中跨软折行时按两端光标的包围盒绘制（已知视觉限制：egui 选区按视觉行分段，本组件暂不拆分）。
pub fn paint_matches(
    ui: &Ui,
    galley: &egui::Galley,
    origin: Pos2,
    matches: &[MatchRange],
    current: Option<MatchRange>,
) {
    if matches.is_empty() {
        return;
    }

    let dark = ui.visuals().dark_mode;
    let offset = origin.to_vec2();
    let painter = ui.painter();
    let other = other_fill(dark);

    for found in matches.iter().take(MAX_HIGHLIGHTED_MATCHES) {
        if Some(*found) == current {
            continue; // 当前项用浓色单独画，避免两层底色叠加
        }
        let rect = match_rect(galley, *found).translate(offset);
        if ui.is_rect_visible(rect) {
            painter.rect_filled(rect, egui::CornerRadius::same(2), other);
        }
    }

    if let Some(current) = current {
        let rect = match_rect(galley, current).translate(offset);
        if ui.is_rect_visible(rect) {
            painter.rect(
                rect.expand(1.0),
                egui::CornerRadius::same(2),
                highlight_fill(dark),
                egui::Stroke::new(1.0, highlight_stroke(dark)),
                egui::StrokeKind::Inside,
            );
        }
    }
}

/// 查找栏渲染配置
#[derive(Debug, Clone)]
pub struct FindBarConfig<'a> {
    /// 唯一标识前缀（同一界面有多个查找栏时必须不同）
    pub id_salt: &'a str,
    /// 是否显示替换区
    pub show_replace: bool,
    /// 是否允许替换（只读场景传 `false`，替换按钮置灰）
    pub replace_enabled: bool,
    /// 查找框提示文案
    pub query_hint: &'a str,
    /// 替换不可用时的提示（`show_replace` 为 `true` 时生效）
    pub read_only_hint: Option<&'a str>,
}

impl<'a> FindBarConfig<'a> {
    /// 创建默认配置：不显示替换区
    pub fn new(id_salt: &'a str) -> Self {
        Self {
            id_salt,
            show_replace: false,
            replace_enabled: false,
            query_hint: "查找内容（↑/↓ 跳转，回车=下一个）",
            read_only_hint: None,
        }
    }

    /// 显示替换区并指定是否允许替换
    pub fn with_replace(mut self, enabled: bool) -> Self {
        self.show_replace = true;
        self.replace_enabled = enabled;
        self
    }

    /// 替换不可用时的提示
    pub fn with_read_only_hint(mut self, hint: &'a str) -> Self {
        self.read_only_hint = Some(hint);
        self
    }
}

/// 查找栏交互结果
///
/// 各字段为 `true` 表示本帧触发了对应动作；插件通常转成延迟动作再统一执行，
/// 避免在渲染过程中同时借用文本与查找状态。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FindBarResponse {
    /// 跳转到下一个匹配
    pub next: bool,
    /// 跳转到上一个匹配
    pub previous: bool,
    /// 替换当前匹配
    pub replace_one: bool,
    /// 替换全部匹配
    pub replace_all: bool,
    /// 关闭查找栏
    pub close: bool,
    /// 查找内容发生变化（命中列表已置为失效）
    pub query_changed: bool,
    /// 大小写规则发生变化（命中列表已置为失效）
    pub match_case_changed: bool,
}

/// 渲染统一的查找 / 替换栏
///
/// `leading` 用于在查找框之前插入插件特有的控件（例如搜索范围 / 对比侧选择器）；
/// 返回 `true` 表示范围发生变化，查找栏会清除当前命中并重算匹配。
///
/// 调用方应在渲染查找栏**之前**对当前文本调用 [`FindState::ensure_matches`]，
/// 这样计数与序号才是本帧的最新值。
pub fn show_find_bar(
    ui: &mut Ui,
    state: &mut FindState,
    config: &FindBarConfig<'_>,
    leading: impl FnOnce(&mut Ui) -> bool,
) -> FindBarResponse {
    let mut response = FindBarResponse::default();
    let query_id = ui.make_persistent_id(Id::new(format!("{}_query", config.id_salt)));

    ui.horizontal_wrapped(|ui| {
        ui.label("🔍");

        if leading(ui) {
            state.on_query_changed();
            response.query_changed = true;
        }

        // 跳转键必须在渲染查找框**之前**消费：单行输入框自己会吃掉回车并主动失焦，
        // 若等控件处理完再判断，回车已经被消费、焦点也已交还，后续按键就失效了。
        // 约定（类似 IDEA）：↓ / 回车 = 下一个，↑ / Shift+回车 = 上一个；
        // 只在查找框持有焦点时处理，编辑器里的 ↑/↓ 仍然是移动光标。
        if ui.ctx().memory(|memory| memory.has_focus(query_id)) {
            let (previous, next) = ui.input_mut(|input| {
                let previous = input.consume_key(egui::Modifiers::SHIFT, egui::Key::Enter)
                    || input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp);
                let next = input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                    || input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown);
                (previous, next)
            });

            if previous {
                response.previous = true;
            } else if next {
                response.next = true;
            }
        }

        let query = ui.add(
            egui::TextEdit::singleline(state.query_mut())
                .id(query_id)
                .desired_width(180.0)
                .hint_text(config.query_hint),
        );
        if state.take_focus_request() {
            query.request_focus();
        }
        if query.changed() {
            state.on_query_changed();
            response.query_changed = true;
        }

        if ui.button("↑").on_hover_text("上一个匹配（↑ 键）").clicked() {
            response.previous = true;
        }
        if ui
            .button("↓")
            .on_hover_text("下一个匹配（↓ 键或回车）")
            .clicked()
        {
            response.next = true;
        }

        let total = state.matches().len();
        let ordinal = state.ordinal().unwrap_or(0);
        if total > 0 {
            ui.label(format!("{ordinal}/{total}"));
        } else if !state.query().is_empty() {
            ui.weak("0/0");
        }
        if total > MAX_HIGHLIGHTED_MATCHES {
            ui.weak(format!("仅高亮前 {MAX_HIGHLIGHTED_MATCHES} 处"));
        }

        if ui.checkbox(state.match_case_mut(), "区分大小写").changed() {
            state.on_match_case_changed();
            response.match_case_changed = true;
        }

        if config.show_replace {
            ui.separator();
            ui.label("替换为");
            let replacement = ui.add(
                egui::TextEdit::singleline(state.replace_mut())
                    .desired_width(180.0)
                    .hint_text("替换内容"),
            );
            if replacement.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                response.replace_one = true;
            }

            if ui
                .add_enabled(
                    state.current().is_some() && config.replace_enabled,
                    egui::Button::new("替换"),
                )
                .on_hover_text("替换当前匹配并跳到下一个")
                .clicked()
            {
                response.replace_one = true;
            }
            if ui
                .add_enabled(
                    !state.query().is_empty() && config.replace_enabled,
                    egui::Button::new("全部替换"),
                )
                .clicked()
            {
                response.replace_all = true;
            }

            if let Some(hint) = config.read_only_hint.filter(|_| !config.replace_enabled) {
                ui.weak(hint);
            } else if !state.message().is_empty() {
                ui.weak(state.message());
            }
        } else if !state.message().is_empty() {
            ui.weak(state.message());
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.small_button("✕").on_hover_text("关闭查找栏").clicked() {
                response.close = true;
            }
        });
    });
    ui.separator();

    response
}

/// 查找 / 替换状态
#[derive(Default)]
pub struct FindState {
    /// 是否展开查找栏
    visible: bool,
    /// 查找内容
    query: String,
    /// 替换内容
    replace: String,
    /// 是否区分大小写
    match_case: bool,
    /// 当前命中（用于替换与「替换全部」的起点计算）
    current: Option<MatchRange>,
    /// 下一次查找的起始字节偏移（替换后从这里继续）
    anchor: Option<usize>,
    /// 上一次动作是替换（用于把「已替换」与「下一处命中」合并成一条提示）
    replaced_once: bool,
    /// 待应用到编辑器的选区（字符下标区间）
    pending_selection: Option<(usize, usize)>,
    /// 是否需要把选区滚动到可见区域（egui 只在交互改变选区时自动滚动）
    pending_scroll: bool,
    /// 是否需要把键盘焦点交给查找输入框（Ctrl+F 打开或工具条打开时置位）
    focus_requested: bool,
    /// 结果提示
    message: String,
    /// 全部命中（按出现顺序），用于匹配总数、序号与高亮所有匹配
    matches: Vec<MatchRange>,
    /// 命中列表对应的查找内容
    matches_query: String,
    /// 命中列表对应的大小写规则
    matches_match_case: bool,
    /// 命中列表是否已失效（文本被编辑、替换、重载后置位）
    matches_stale: bool,
}

impl FindState {
    /// 创建空的查找状态
    pub fn new() -> Self {
        Self::default()
    }

    /// 查找栏是否可见
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// 展开查找栏并请求聚焦查找框
    pub fn open(&mut self) {
        self.visible = true;
        self.focus_requested = true;
    }

    /// 收起查找栏并清空命中（查找内容保留，便于再次打开）
    pub fn close(&mut self) {
        self.visible = false;
        self.focus_requested = false;
        self.clear_current();
        self.matches.clear();
        self.matches_query.clear();
        self.message.clear();
    }

    /// 查找内容
    pub fn query(&self) -> &str {
        &self.query
    }

    /// 查找内容的可变引用（查找栏使用）
    pub fn query_mut(&mut self) -> &mut String {
        &mut self.query
    }

    /// 设置查找内容（供测试使用）
    #[cfg(test)]
    pub fn set_query(&mut self, query: &str) {
        self.query.clear();
        self.query.push_str(query);
        self.on_query_changed();
    }

    /// 替换内容的可变引用（查找栏使用）
    pub fn replace_mut(&mut self) -> &mut String {
        &mut self.replace
    }

    /// 设置替换内容（供测试使用）
    #[cfg(test)]
    pub fn set_replace(&mut self, replacement: &str) {
        self.replace.clear();
        self.replace.push_str(replacement);
    }

    /// 大小写规则的可变引用（查找栏使用）
    pub fn match_case_mut(&mut self) -> &mut bool {
        &mut self.match_case
    }

    /// 当前命中
    pub fn current(&self) -> Option<MatchRange> {
        self.current
    }

    /// 全部命中
    pub fn matches(&self) -> &[MatchRange] {
        &self.matches
    }
    /// 当前命中在命中列表中的序号（从 1 开始）
    ///
    /// 命中列表按位置有序，用二分查找避免每帧线性扫描。
    pub fn ordinal(&self) -> Option<usize> {
        self.index_of(self.current?).map(|index| index + 1)
    }

    /// 结果提示
    pub fn message(&self) -> &str {
        &self.message
    }

    /// 设置结果提示（插件用于报告只读、范围不可用等场景）
    pub fn set_message(&mut self, message: impl Into<String>) {
        self.message = message.into();
    }

    /// 是否有待应用的选区
    #[cfg(test)]
    pub fn pending_selection(&self) -> Option<(usize, usize)> {
        self.pending_selection
    }

    /// 是否有待执行的滚动
    pub fn pending_scroll(&self) -> bool {
        self.pending_scroll
    }

    /// 是否已请求查找框聚焦
    #[cfg(test)]
    pub fn focus_requested(&self) -> bool {
        self.focus_requested
    }

    /// 消费聚焦请求（返回是否曾请求）
    pub fn take_focus_request(&mut self) -> bool {
        std::mem::take(&mut self.focus_requested)
    }

    /// 消费待应用的选区
    pub fn take_pending_selection(&mut self) -> Option<(usize, usize)> {
        self.pending_selection.take()
    }

    /// 消费待执行的滚动请求
    pub fn take_pending_scroll(&mut self) -> bool {
        std::mem::take(&mut self.pending_scroll)
    }

    /// 请求把当前命中滚动到可见区域
    pub fn request_scroll(&mut self) {
        self.pending_scroll = true;
    }

    /// 按需重算命中列表（查找内容或大小写规则变化时）
    ///
    /// **缓存键不包含文本内容**：文本被编辑、切换搜索目标/范围后，调用方必须显式调用
    /// [`FindState::invalidate_matches`]，否则会继续复用旧文本的字节/字符下标。
    pub fn ensure_matches(&mut self, text: &str) {
        if !self.matches_stale
            && self.matches_query == self.query
            && self.matches_match_case == self.match_case
        {
            return;
        }

        self.matches = find_all(text, &self.query, self.match_case);
        self.matches_query.clear();
        self.matches_query.push_str(&self.query);
        self.matches_match_case = self.match_case;
        self.matches_stale = false;
    }

    /// 把命中列表标记为失效（下一次查找时重算）
    pub fn invalidate_matches(&mut self) {
        self.matches_stale = true;
    }

    /// 查找内容变化：旧命中与当前定位都失效
    pub fn on_query_changed(&mut self) {
        self.current = None;
        self.anchor = None;
        self.pending_selection = None;
        self.pending_scroll = false;
        self.message.clear();
        self.invalidate_matches();
    }

    /// 大小写规则变化：旧命中与当前定位都失效
    pub fn on_match_case_changed(&mut self) {
        self.current = None;
        self.anchor = None;
        self.pending_selection = None;
        self.pending_scroll = false;
        self.invalidate_matches();
    }

    /// 清除当前命中与待应用选区（文本编辑、切换文档后调用）
    pub fn clear_current(&mut self) {
        self.current = None;
        self.anchor = None;
        self.pending_selection = None;
        self.pending_scroll = false;
        self.replaced_once = false;
    }

    /// 在当前文本中查找下一个 / 上一个匹配
    ///
    /// 命中列表由 [`FindState::ensure_matches`] 缓存，导航只在列表内移动下标并环绕，
    /// 因此可以同时给出「匹配总数」和「当前序号」。成功时把命中写入
    /// `pending_selection`（供 [`apply_pending_selection`] 应用到编辑器）。
    pub fn step(&mut self, text: &str, forward: bool) -> Option<MatchRange> {
        if self.query.is_empty() {
            self.message = "请输入查找内容".to_string();
            return None;
        }

        self.ensure_matches(text);

        if self.matches.is_empty() {
            self.message = if self.replaced_once {
                "已替换 1 处 · 未找到更多匹配".to_string()
            } else {
                "未找到匹配".to_string()
            };
            self.replaced_once = false;
            self.current = None;
            return None;
        }

        let total = self.matches.len();
        let current_index = self.current.and_then(|current| self.index_of(current));
        let anchor = self.anchor.unwrap_or(if forward { 0 } else { text.len() });

        let next_index = match (current_index, forward) {
            (Some(index), true) => (index + 1) % total,
            (Some(index), false) => (index + total - 1) % total,
            (None, true) => {
                // 锚点之后的第一处；锚点在文末时环绕到第一处
                self.matches
                    .partition_point(|found| found.start_byte < anchor)
                    % total
            }
            (None, false) => {
                // 锚点之前的最后一处；锚点在开头时环绕到最后一处
                let before = self
                    .matches
                    .partition_point(|found| found.end_byte <= anchor);
                if before == 0 { total - 1 } else { before - 1 }
            }
        };

        let found = self.matches[next_index];
        let line = line_number(text, found.start_byte);
        self.message = if self.replaced_once {
            format!("已替换 1 处 · 下一处第 {line} 行")
        } else {
            format!("第 {line} 行")
        };
        self.replaced_once = false;
        self.anchor = Some(if forward {
            found.end_byte
        } else {
            found.start_byte
        });
        self.current = Some(found);
        self.pending_selection = Some((found.start_char, found.end_char));
        self.pending_scroll = true;
        Some(found)
    }

    /// 替换当前匹配，并把查找起点移到替换内容之后
    ///
    /// 只有当前命中仍与查找内容一致时才替换（文本可能已被手动编辑）。
    pub fn replace_current(&mut self, text: &mut String) -> ReplaceOutcome {
        if self.query.is_empty() {
            self.message = "请输入查找内容".to_string();
            return ReplaceOutcome::EmptyQuery;
        }

        let valid = self.current.filter(|range| {
            text.get(range.start_byte..range.end_byte)
                .is_some_and(|slice| matches_query(slice, &self.query, self.match_case))
        });
        let Some(range) = valid else {
            self.current = None;
            self.message = "请先查找匹配".to_string();
            return ReplaceOutcome::NoCurrent;
        };

        let replacement_len = self.replace.len();
        text.replace_range(range.start_byte..range.end_byte, &self.replace);
        self.anchor = Some(range.start_byte + replacement_len);
        self.current = None;
        self.pending_selection = None;
        self.pending_scroll = false;
        self.replaced_once = true;
        self.invalidate_matches();
        self.message = "已替换 1 处".to_string();

        ReplaceOutcome::Replaced {
            start_byte: range.start_byte,
        }
    }

    /// 替换全部匹配，返回替换数量
    ///
    /// `None` 表示查找内容为空；`Some(0)` 表示未找到匹配。
    pub fn replace_all_in(&mut self, text: &mut String) -> Option<usize> {
        if self.query.is_empty() {
            self.message = "请输入查找内容".to_string();
            return None;
        }

        let (replaced_text, count) = replace_all(text, &self.query, &self.replace, self.match_case);

        if count == 0 {
            self.current = None;
            self.message = "未找到匹配".to_string();
            return Some(0);
        }

        *text = replaced_text;
        self.current = None;
        self.anchor = None;
        self.pending_selection = None;
        self.pending_scroll = false;
        self.replaced_once = false;
        self.invalidate_matches();
        self.message = format!("已替换 {count} 处");
        Some(count)
    }

    /// 命中在列表中的下标（列表有序，二分查找）
    fn index_of(&self, range: MatchRange) -> Option<usize> {
        let index = self
            .matches
            .partition_point(|found| found.start_char < range.start_char);
        self.matches
            .get(index)
            .filter(|found| found.start_char == range.start_char)
            .map(|_| index)
    }
}

/// 替换当前匹配的结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaceOutcome {
    /// 替换成功（返回被替换内容的起始字节）
    Replaced {
        /// 被替换内容的起始字节偏移
        start_byte: usize,
    },
    /// 没有可替换的当前命中
    NoCurrent,
    /// 查找内容为空
    EmptyQuery,
}

/// `Ctrl+F` 是否应由当前插件接管
///
/// 该组合键同时是 app 级的「聚焦插件搜索框」快捷键，约定：
/// - 编辑器有焦点（正在编辑文本）或查找栏已打开时由插件接管；
/// - 焦点在**其它文本输入框**（全局搜索框、别的插件的输入框）时不接管，留给全局搜索；
/// - 焦点不在任何输入上（例如刚点过列表）时也接管——此时用户显然在该插件里操作。
///   注意：app 的 `handle_shortcuts` 会在本帧先聚焦全局搜索框，因此“本帧没有输入焦点”的
///   情形通常会被判定为“焦点在其它输入框”；可稳定复现的接管路径仍是前两条。
///
/// `editor_had_focus` 必须传**上一帧**的状态：app 的 `handle_shortcuts` 在插件之前执行，
/// 且 egui 的 `request_focus` 当帧立即生效——按 `Ctrl+F` 的那一帧，焦点已被全局搜索框抢走，
/// 用当帧状态判断会永远判否，查找栏就打不开了。
pub fn should_capture_find_shortcut(
    editor_had_focus: bool,
    find_visible: bool,
    other_text_input_focused: bool,
) -> bool {
    editor_had_focus || find_visible || !other_text_input_focused
}

/// 处理 `Ctrl+F`：条件满足时消费按键并展开查找栏
///
/// 返回 `true` 表示本次打开了查找栏。插件在渲染自己的内容之前调用；
/// 已经 `consume_key`，app 级快捷键本帧仍会聚焦全局搜索框，但本插件随后请求
/// 聚焦查找框（更晚的请求生效），最终焦点落在查找框。
pub fn handle_find_shortcut(ctx: &Context, state: &mut FindState, editor_had_focus: bool) -> bool {
    let other_text_input_focused =
        ctx.wants_keyboard_input() && !editor_had_focus && !state.visible;
    if !should_capture_find_shortcut(editor_had_focus, state.visible, other_text_input_focused) {
        return false;
    }

    let consumed = ctx.input_mut(|input| input.consume_key(egui::Modifiers::CTRL, egui::Key::F));
    if !consumed {
        return false;
    }

    state.open();
    true
}

/// 把待应用的查找选区写入指定编辑器
///
/// 这里算出的 Id 必须与 `TextEdit::id(...)` 使用的一致：
/// `TextEdit::id_salt(s)` 内部把 salt 包成 `Id::new(s)` 再经 `Ui::make_persistent_id`，
/// 直接传 `&str` 会得到另一个 Id，于是选区被写到别的状态槽位（编辑器读不到）。
///
/// 返回是否写入了选区；写入时会同时请求把选区滚动到可见区域
/// （egui 只在「本帧交互改变选区」时自动滚动）。
pub fn apply_pending_selection(ctx: &Context, editor_id: Id, state: &mut FindState) -> bool {
    let Some((start, end)) = state.take_pending_selection() else {
        return false;
    };

    let mut text_state = egui::text_edit::TextEditState::load(ctx, editor_id).unwrap_or_default();
    text_state
        .cursor
        .set_char_range(Some(egui::text::CCursorRange::two(
            CCursor::new(start),
            CCursor::new(end),
        )));
    text_state.store(ctx, editor_id);
    state.request_scroll();

    true
}

/// 把当前命中滚动到可见区域
///
/// 外部设置的查找选区不会触發 egui 的自动滚动，需要在渲染完编辑器后手动调用。
pub fn scroll_to_current(ui: &mut Ui, galley: &egui::Galley, origin: Pos2, state: &mut FindState) {
    if !state.take_pending_scroll() {
        return;
    }

    if let Some(range) = state.current() {
        let cursor_rect = galley.pos_from_ccursor(CCursor::new(range.end_char));
        ui.scroll_to_rect(cursor_rect.translate(origin.to_vec2()), None);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FindState, ReplaceOutcome, find_all, line_number, matches_query, replace_all,
        should_capture_find_shortcut,
    };

    #[test]
    fn finds_all_matches_with_and_without_case() {
        let text = "Name = a\nname = b\n";

        let insensitive = find_all(text, "name", false);
        assert_eq!(insensitive.len(), 2, "不区分大小写应命中两处");
        assert_eq!(
            &text[insensitive[0].start_byte..insensitive[0].end_byte],
            "Name"
        );
        assert_eq!(
            &text[insensitive[1].start_byte..insensitive[1].end_byte],
            "name"
        );

        let sensitive = find_all(text, "name", true);
        assert_eq!(sensitive.len(), 1, "区分大小写只命中一处");
        assert_eq!(
            &text[sensitive[0].start_byte..sensitive[0].end_byte],
            "name"
        );

        assert!(find_all(text, "missing", true).is_empty());
        assert!(find_all(text, "", true).is_empty(), "空查询不应命中");
    }

    #[test]
    fn find_all_reports_char_indices_and_skips_overlaps() {
        let text = "配置 = 1\n键 = 2\n";

        let matches = find_all(text, "键", true);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].start_byte, 11, "字节偏移");
        assert_eq!(matches[0].start_char, 7, "字符下标（供编辑器选区使用）");

        let overlaps = find_all("aaa", "aa", true);
        assert_eq!(overlaps.len(), 1, "命中之间不重叠");
    }

    #[test]
    fn find_all_recurses_char_indices_across_many_matches() {
        let text = "key = 1\n".repeat(2_000);
        let matches = find_all(&text, "key", true);
        assert_eq!(matches.len(), 2_000);
        assert_eq!(matches[1].start_byte, 8);
        assert_eq!(matches[1].start_char, 8);
        assert_eq!(&text[matches[1].start_byte..matches[1].end_byte], "key");

        // 中文混排：字节与字符下标必须同步递推
        let mixed = "配置 = 1\n".repeat(100);
        let matches = find_all(&mixed, "配置", true);
        assert_eq!(matches.len(), 100);
        assert_eq!(matches[1].start_byte, 11);
        assert_eq!(matches[1].start_char, 7);
    }

    #[test]
    fn replaces_all_matches_without_overlap() {
        let (text, count) = replace_all("aaa", "aa", "b", true);
        assert_eq!((text.as_str(), count), ("ba", 1), "替换不重叠");

        let (text, count) = replace_all("Key = 1\nkey = 2\n", "key", "param", false);
        assert_eq!(text, "param = 1\nparam = 2\n");
        assert_eq!(count, 2);

        let (text, count) = replace_all("nothing", "zz", "x", false);
        assert_eq!((text.as_str(), count), ("nothing", 0));
    }

    #[test]
    fn counts_lines_for_match_position() {
        assert_eq!(line_number("a\nb\nc", 0), 1);
        assert_eq!(line_number("a\nb\nc", 2), 2);
        assert_eq!(line_number("a\nb\nc", 4), 3);
        assert_eq!(line_number("a\nb\nc", 999), 3, "越界偏移按文本末尾计算");
    }

    #[test]
    fn matches_query_compares_complete_slice() {
        assert!(matches_query("Name", "name", false));
        assert!(!matches_query("Names", "name", false));
        assert!(!matches_query("name", "Name", true));
    }

    #[test]
    fn captures_find_shortcut_only_in_editor_context() {
        assert!(
            should_capture_find_shortcut(true, false, true),
            "编辑器聚焦时接管"
        );
        assert!(
            should_capture_find_shortcut(false, true, true),
            "查找栏已打开时接管"
        );
        assert!(
            should_capture_find_shortcut(false, false, false),
            "焦点不在任何输入框（例如刚点过列表）时也接管"
        );
        assert!(
            !should_capture_find_shortcut(false, false, true),
            "焦点在其它输入框（全局搜索框、别的插件）时留给全局搜索"
        );
    }

    #[test]
    fn state_caches_matches_until_invalidated() {
        let mut state = FindState::new();
        state.set_query("key");

        state.ensure_matches("key key");
        assert_eq!(state.matches().len(), 2);
        assert_eq!(state.ordinal(), None, "未定位时没有当前序号");

        let first = state.step("key key", true).expect("应命中");
        assert_eq!(first.start_byte, 0);
        assert_eq!(state.ordinal(), Some(1));
        assert_eq!(state.message(), "第 1 行");

        let second = state.step("key key", true).expect("应命中第二处");
        assert_eq!(second.start_byte, 4);
        assert_eq!(state.ordinal(), Some(2));

        // 到末尾后环绕
        let wrapped = state.step("key key", true).expect("应环绕");
        assert_eq!(wrapped.start_byte, 0);

        // 文本没变、规则没变时不会重算（命中列表保持同一份内容）
        state.ensure_matches("key key");
        assert_eq!(state.matches().len(), 2);

        state.invalidate_matches();
        state.ensure_matches("key");
        assert_eq!(state.matches().len(), 1, "失效后按新文本重算");
    }

    #[test]
    fn state_steps_backwards_and_reports_no_match() {
        let mut state = FindState::new();
        state.set_query("key");
        state.ensure_matches("key\nkey\nkey");

        let last = state.step("key\nkey\nkey", false).expect("从末尾向前查");
        assert_eq!(last.start_byte, 8, "没有当前项时从文档末尾向前找最后一条");

        let previous = state.step("key\nkey\nkey", false).expect("继续向前");
        assert_eq!(previous.start_byte, 4);

        state.set_query("missing");
        assert_eq!(state.step("key", true), None);
        assert_eq!(state.message(), "未找到匹配");
    }

    #[test]
    fn state_replaces_current_and_all() {
        let mut text = "key = 1\nother = 2\nkey = 3\n".to_string();
        let mut state = FindState::new();
        state.set_query("key");
        state.set_replace("param");

        assert_eq!(
            state.replace_current(&mut text),
            ReplaceOutcome::NoCurrent,
            "未定位时不能替换"
        );

        state.step(&text, true);
        assert_eq!(
            state.replace_current(&mut text),
            ReplaceOutcome::Replaced { start_byte: 0 }
        );
        assert_eq!(text, "param = 1\nother = 2\nkey = 3\n");
        assert_eq!(state.message(), "已替换 1 处");

        // 替换后继续查找时提示合并「已替换」
        state.step(&text, true);
        assert!(state.message().contains("已替换 1 处"));

        let count = state.replace_all_in(&mut text);
        assert_eq!(count, Some(1));
        assert_eq!(text, "param = 1\nother = 2\nparam = 3\n");
        assert_eq!(state.message(), "已替换 1 处");

        state.set_query("missing");
        assert_eq!(state.replace_all_in(&mut text), Some(0));
        assert_eq!(state.message(), "未找到匹配");

        state.set_query("");
        assert_eq!(state.replace_current(&mut text), ReplaceOutcome::EmptyQuery);
    }
}
