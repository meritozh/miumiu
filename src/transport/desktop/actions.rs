use gpui::{actions, App, KeyBinding, Menu, MenuItem, OsAction};
use gpui_component::input::{Copy, Cut, Paste, SelectAll};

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
const COMPOSER: &str = "MiuMiuComposer";
const TRANSCRIPT: &str = "MiuMiuTranscript";
const PALETTE: &str = "MiuMiuPalette";

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-n", NewSession, Some(ROOT)),
        KeyBinding::new("ctrl-n", NewSession, Some(ROOT)),
        KeyBinding::new("cmd-p", OpenCommands, Some(ROOT)),
        KeyBinding::new("ctrl-p", OpenCommands, Some(ROOT)),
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
        KeyBinding::new("cmd-q", QuitApp, Some(ROOT)),
        KeyBinding::new("cmd-l", FocusComposer, Some(ROOT)),
        KeyBinding::new("ctrl-l", FocusComposer, Some(ROOT)),
        KeyBinding::new("enter", ConfirmArmed, Some(ROOT)),
        KeyBinding::new("up", TranscriptUp, Some(TRANSCRIPT)),
        KeyBinding::new("down", TranscriptDown, Some(TRANSCRIPT)),
        KeyBinding::new("enter", ToggleSelection, Some(TRANSCRIPT)),
        KeyBinding::new("d", InspectSelection, Some(TRANSCRIPT)),
        KeyBinding::new("up", SlashPrev, Some(COMPOSER)),
        KeyBinding::new("down", SlashNext, Some(COMPOSER)),
        KeyBinding::new("tab", ConfirmSlash, Some(COMPOSER)),
        KeyBinding::new("up", HistoryPrev, Some(COMPOSER)),
        KeyBinding::new("down", HistoryNext, Some(COMPOSER)),
        KeyBinding::new("escape", CloseCommands, Some(PALETTE)),
    ]);
}

pub fn app_menus() -> Vec<Menu> {
    vec![
        Menu {
            name: "MiuMiu".into(),
            items: vec![
                MenuItem::action("New Session", NewSession),
                MenuItem::action("Sessions…", OpenSessions),
                MenuItem::separator(),
                MenuItem::action("Quit MiuMiu", QuitApp),
            ],
            disabled: false,
        },
        Menu {
            name: "Edit".into(),
            items: vec![
                MenuItem::os_action("Cut", Cut, OsAction::Cut),
                MenuItem::os_action("Copy", Copy, OsAction::Copy),
                MenuItem::os_action("Paste", Paste, OsAction::Paste),
                MenuItem::separator(),
                MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
            ],
            disabled: false,
        },
        Menu {
            name: "View".into(),
            items: vec![
                MenuItem::action("Toggle Sessions", ToggleSidebar),
                MenuItem::action("Toggle Runtime Details", ToggleDetails),
                MenuItem::action("Toggle Thinking", ToggleThinking),
                MenuItem::action("Toggle Operations", ToggleOperations),
                MenuItem::separator(),
                MenuItem::action("Command Palette…", OpenCommands),
            ],
            disabled: false,
        },
        Menu {
            name: "Session".into(),
            items: vec![
                MenuItem::action("Send", SubmitComposer),
                MenuItem::action("Abort Turn", AbortTurn),
                MenuItem::action("Focus Composer", FocusComposer),
            ],
            disabled: false,
        },
    ]
}

pub fn root_context() -> &'static str {
    ROOT
}

pub fn composer_context() -> &'static str {
    COMPOSER
}

pub fn transcript_context() -> &'static str {
    TRANSCRIPT
}

pub fn palette_context() -> &'static str {
    PALETTE
}
