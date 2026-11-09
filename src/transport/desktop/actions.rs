use gpui_kit::component::input::{Copy, Cut, Paste, SelectAll};
use gpui_kit::{actions, App, KeyBinding, Menu, MenuItem, OsAction};

actions!(
    miumiu_desktop,
    [
        NewSession,
        OpenSessions,
        ToggleSidebar,
        ToggleDetails,
        ToggleThinking,
        ToggleOperations,
        OpenCommands,
        CloseCommands,
        FocusComposer,
        FocusSidebarSearch,
        AbortTurn,
        SubmitComposer,
        Escape,
        Interrupt,
        ConfirmArmed,
        QuitApp,
        SlashNext,
        SlashPrev,
        FileNext,
        FilePrev,
        HistoryPrev,
        HistoryNext,
        InspectSelection,
        ToggleSelection,
        TranscriptUp,
        TranscriptDown,
        ConfirmSlash,
        ConfirmFile,
    ]
);

const ROOT: &str = "MiuMiu";
const TRANSCRIPT: &str = "MiuMiuTranscript";
const PALETTE: &str = "MiuMiuPalette";

pub fn init(cx: &mut App) {
    cx.on_action(|_: &QuitApp, cx| cx.quit());
    cx.bind_keys([
        KeyBinding::new("cmd-n", NewSession, Some(ROOT)),
        KeyBinding::new("ctrl-n", NewSession, Some(ROOT)),
        KeyBinding::new("cmd-p", OpenCommands, Some(ROOT)),
        KeyBinding::new("ctrl-p", OpenCommands, Some(ROOT)),
        KeyBinding::new("cmd-k", OpenCommands, Some(ROOT)),
        KeyBinding::new("ctrl-k", OpenCommands, Some(ROOT)),
        KeyBinding::new("cmd-shift-f", FocusSidebarSearch, Some(ROOT)),
        KeyBinding::new("ctrl-shift-f", FocusSidebarSearch, Some(ROOT)),
        KeyBinding::new("cmd-b", ToggleDetails, Some(ROOT)),
        KeyBinding::new("ctrl-b", ToggleDetails, Some(ROOT)),
        KeyBinding::new("cmd-t", ToggleThinking, Some(ROOT)),
        KeyBinding::new("ctrl-t", ToggleThinking, Some(ROOT)),
        KeyBinding::new("cmd-o", ToggleOperations, Some(ROOT)),
        KeyBinding::new("ctrl-o", ToggleOperations, Some(ROOT)),
        KeyBinding::new("cmd-shift-s", ToggleSidebar, Some(ROOT)),
        KeyBinding::new("ctrl-shift-s", ToggleSidebar, Some(ROOT)),
        KeyBinding::new("cmd-.", AbortTurn, Some(ROOT)),
        KeyBinding::new("ctrl-.", AbortTurn, Some(ROOT)),
        KeyBinding::new("escape", Escape, Some(ROOT)),
        KeyBinding::new("cmd-q", QuitApp, None),
        KeyBinding::new("cmd-l", FocusComposer, Some(ROOT)),
        KeyBinding::new("ctrl-l", FocusComposer, Some(ROOT)),
        KeyBinding::new("cmd-d", InspectSelection, Some(ROOT)),
        KeyBinding::new("escape", CloseCommands, Some(PALETTE)),
    ]);
}

pub fn app_menus() -> Vec<Menu> {
    vec![
        Menu {
            name: "MiuMiu".into(),
            items: vec![
                MenuItem::action("新建会话", NewSession),
                MenuItem::action("浏览会话…", OpenSessions),
                MenuItem::separator(),
                MenuItem::action("退出 MiuMiu", QuitApp),
            ],
            disabled: false,
        },
        Menu {
            name: "编辑".into(),
            items: vec![
                MenuItem::os_action("剪切", Cut, OsAction::Cut),
                MenuItem::os_action("复制", Copy, OsAction::Copy),
                MenuItem::os_action("粘贴", Paste, OsAction::Paste),
                MenuItem::separator(),
                MenuItem::os_action("全选", SelectAll, OsAction::SelectAll),
            ],
            disabled: false,
        },
        Menu {
            name: "显示".into(),
            items: vec![
                MenuItem::action("切换会话侧栏", ToggleSidebar),
                MenuItem::action("切换运行详情", ToggleDetails),
                MenuItem::action("切换思考显示", ToggleThinking),
                MenuItem::action("切换操作展开", ToggleOperations),
                MenuItem::separator(),
                MenuItem::action("搜索会话", FocusSidebarSearch),
                MenuItem::action("命令面板…", OpenCommands),
            ],
            disabled: false,
        },
        Menu {
            name: "会话".into(),
            items: vec![
                MenuItem::action("发送", SubmitComposer),
                MenuItem::action("中断回合", AbortTurn),
                MenuItem::action("聚焦输入框", FocusComposer),
            ],
            disabled: false,
        },
    ]
}

pub fn root_context() -> &'static str {
    ROOT
}

pub fn transcript_context() -> &'static str {
    TRANSCRIPT
}

pub fn palette_context() -> &'static str {
    PALETTE
}
