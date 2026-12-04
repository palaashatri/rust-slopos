//! Input and window events delivered to applications, in logical pixels.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerButton {
    Primary,
    Middle,
    Secondary,
    Other(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub logo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Character(char),
    Enter,
    Escape,
    Tab,
    Backspace,
    Delete,
    Space,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Function(u8),
    /// A key with no SLOPOS meaning; carries the X keysym.
    Other(u32),
}

/// What a file drop asks for: a copy, or a move (the sender's wish).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropAction {
    Copy,
    Move,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    PointerMoved {
        x: i32,
        y: i32,
    },
    PointerPressed {
        x: i32,
        y: i32,
        button: PointerButton,
    },
    PointerReleased {
        x: i32,
        y: i32,
        button: PointerButton,
    },
    PointerLeft,
    /// Sent right after the second of two quick primary presses at nearly the
    /// same place (the platform's double-click rule).
    DoubleClicked {
        x: i32,
        y: i32,
    },
    /// Wheel steps: positive `dy` scrolls down.
    Scroll {
        dx: i32,
        dy: i32,
    },
    KeyPressed {
        key: Key,
        modifiers: Modifiers,
    },
    FocusChanged(bool),
    /// New logical size of the window content.
    Resized {
        width: u32,
        height: u32,
    },
    CloseRequested,
    /// A timer started with [`crate::platform::Control::start_timer`] fired.
    Timer(u64),
    /// The window was mapped (`true`) or unmapped (`false`): shown, hidden,
    /// minimised or moved off the current workspace. An app that samples
    /// something periodically stops while it is `false`.
    Visibility(bool),
    /// Another thread called [`crate::platform::Proxy::wake`].
    Wake,
    /// An assistive technology asked for an action on a node.
    Accessibility(AccessibilityRequest),
    /// Clipboard text arrived after [`crate::platform::Control::request_paste`].
    Paste(String),
    /// Files were dropped on a window that opted in with
    /// [`crate::platform::WindowOptions::accept_file_drops`], at `x`, `y`
    /// (logical, window relative). The paths are local, unique and bounded;
    /// what they are is up to the sender, so a receiver checks each one.
    FilesDropped {
        paths: Vec<std::path::PathBuf>,
        x: i32,
        y: i32,
        action: DropAction,
    },
    /// Files are being dragged over this window (position as for
    /// [`Event::FilesDropped`]); sent while the pointer moves, so the app
    /// can show where a drop would land.
    FileDragOver {
        x: i32,
        y: i32,
    },
    /// The drag over this window ended without a drop.
    FileDragLeft,
    /// A file drag started with [`crate::platform::Control::start_file_drag`]
    /// ended. `delivered` is true when another window took the drop, so the
    /// app must not also act on the release; false when nothing took it.
    FileDragFinished {
        delivered: bool,
    },
    /// The desktop's global menu bar chose menu `menu`, item `item` of the
    /// app's [`crate::platform::App::menu_bar`].
    /// [`crate::controls::menu::MenuBar::handle`] turns it into a choice.
    MenuChosen {
        menu: usize,
        item: usize,
    },
    /// The desktop started (`true`) or stopped showing the app's menus in
    /// its global menu bar. [`crate::controls::menu::MenuBar::handle`]
    /// applies it; the app then lays out again for the bar's new height.
    GlobalMenu(bool),
    /// Input for popup `id` (see [`crate::platform::Control::open_popup`]),
    /// in the popup's own logical coordinates. While a grabbing popup is
    /// open, presses outside every window of the app arrive here too, with
    /// coordinates outside the popup's bounds.
    Popup {
        id: u64,
        event: Box<Event>,
    },
    /// A shortcut from [`crate::platform::WindowOptions::global_keys`] was
    /// pressed, wherever the keyboard focus was. `keysym` is the X keysym.
    GlobalKey {
        keysym: u32,
        modifiers: Modifiers,
    },
    /// Composition or committed text from the input method (IBus). Text
    /// fields apply it through [`crate::controls::text_field::TextField::handle`].
    InputMethod(crate::input_method::InputMethodEvent),
    /// Whether the input method is in use for this window. Sent once at
    /// start-up, and again when the input method daemon disconnects.
    InputMethodStatus(crate::input_method::InputMethodStatus),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessibilityRequest {
    /// Activate the node (press a button).
    Click(u64),
    /// Move keyboard focus to the node.
    Focus(u64),
    /// Replace the value of an editable node (text fields).
    SetValue(u64, String),
    /// Step a range control (sliders) up or down.
    Increment(u64),
    Decrement(u64),
}
