//! Native application menu and keyboard equivalents. Editing roles stay routed
//! to the field that owns focus, including the operating system's IME.
use nsh_core::{
    desktop::MenuRole,
    element::desktop::{set_application_menu, MenuItem},
    prelude::*,
};

#[derive(Clone, Copy)]
pub(super) enum Action {
    New,
    Commands,
    Search,
    Details,
    Thinking,
    Operations,
    Sidebar,
    Abort,
    Focus,
    Inspect,
    Escape,
    Submit,
    Refresh,
    Undo,
    Clear,
}
impl Action {
    pub const PALETTE: [Self; 7] = [
        Self::New,
        Self::Refresh,
        Self::Undo,
        Self::Clear,
        Self::Details,
        Self::Thinking,
        Self::Operations,
    ];
    pub fn navigates_to_chat(self) -> bool {
        matches!(self, Self::New | Self::Search)
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::New => "新会话",
            Self::Commands => "命令面板…",
            Self::Search => "搜索会话",
            Self::Details => "运行详情",
            Self::Thinking => "显示或隐藏思考",
            Self::Operations => "展开或折叠操作",
            Self::Sidebar => "切换会话侧栏",
            Self::Abort => "中断回合",
            Self::Focus => "聚焦输入框",
            Self::Inspect => "查看所选消息",
            Self::Escape => "关闭",
            Self::Submit => "发送",
            Self::Refresh => "刷新连接",
            Self::Undo => "撤销上一轮",
            Self::Clear => "清空会话…",
        }
    }
}

pub(super) fn install_menu(chat_active: bool, run: impl Fn(Action) + Copy + 'static) {
    use Action::*;
    let item = |action: Action, shortcut: Option<&str>| {
        let mut item = MenuItem::new(action.label())
            .disabled(!chat_active && !action.navigates_to_chat())
            .on_select(move || run(action));
        if let Some(shortcut) = shortcut {
            item = item.shortcut(shortcut);
        }
        item
    };
    set_application_menu(vec![
        MenuItem::submenu(
            "MiuMiu",
            [
                item(New, Some("mod+n")),
                MenuItem::separator(),
                MenuItem::role(MenuRole::Quit),
            ],
        ),
        MenuItem::submenu(
            "编辑",
            [
                MenuRole::Cut,
                MenuRole::Copy,
                MenuRole::Paste,
                MenuRole::SelectAll,
            ]
            .map(MenuItem::role),
        ),
        MenuItem::submenu(
            "显示",
            [
                item(Commands, Some("mod+k")),
                item(Search, Some("mod+shift+f")),
                item(Sidebar, Some("mod+shift+s")),
                item(Details, Some("mod+b")),
                item(Thinking, Some("mod+t")),
                item(Operations, Some("mod+o")),
                item(Inspect, Some("mod+d")),
            ],
        ),
        MenuItem::submenu(
            "会话",
            [
                item(Submit, None),
                item(Abort, Some("mod+.")),
                item(Focus, Some("mod+l")),
            ],
        ),
    ]);
}

pub(super) fn chat_keys(run: impl Fn(Action) + Copy + 'static) {
    use Action::*;
    on_key("mod+p", move |_| run(Commands));
    on_key("escape", move |_| run(Escape));
    // Keep the Control aliases from the previous macOS desktop. Elsewhere
    // Control is already the native menu's primary modifier.
    if apple_keys() {
        for (keys, action) in [
            ("ctrl+n", New),
            ("ctrl+p", Commands),
            ("ctrl+k", Commands),
            ("ctrl+shift+f", Search),
            ("ctrl+b", Details),
            ("ctrl+t", Thinking),
            ("ctrl+o", Operations),
            ("ctrl+shift+s", Sidebar),
            ("ctrl+.", Abort),
            ("ctrl+l", Focus),
        ] {
            on_key(keys, move |_| run(action));
        }
    }
}
