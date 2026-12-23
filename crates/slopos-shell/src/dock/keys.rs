//! Keyboard navigation of the Dock as plain state, tested without X.
//!
//! The Dock window is never given the keyboard focus by the window manager,
//! so a global shortcut starts this mode and a grabbing popup receives the
//! keys. Left and Right move between tiles, Enter or Space starts the tile,
//! Up opens its window previews, Menu or Shift+F10 opens the context menu
//! and Escape leaves.

use slopos_ui::event::{Key, Modifiers};

/// X keysym of the Menu key.
pub const XK_MENU: u32 = 0xff67;

/// Where keyboard focus is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    /// On a tile.
    Tile(usize),
    /// On a window thumbnail of a tile's previews (top-most window first).
    Preview { tile: usize, window: usize },
}

/// What the Dock should do after a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The key means nothing here.
    Ignored,
    /// Focus moved; repaint.
    Moved,
    /// Leave keyboard mode.
    Leave,
    /// Start or raise the tile, then leave.
    Activate(usize),
    /// Open the previews of the tile (focus is already on the first window).
    OpenPreview(usize),
    /// Back from the previews to the tile; close them.
    ClosePreview,
    /// Raise the window, then leave.
    ActivateWindow { tile: usize, window: usize },
    /// Ask the window to close; its previews close with it.
    CloseWindow { tile: usize, window: usize },
    /// Open the context menu for the tile and leave.
    Menu(usize),
}

/// What the navigation needs to know about the Dock's current contents.
pub trait Layout {
    fn tiles(&self) -> usize;
    /// Windows a tile's previews show (zero when it has none).
    fn previews(&self, tile: usize) -> usize;
}

/// The keyboard focus and how keys move it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Navigator {
    pub focus: Focus,
}

impl Navigator {
    /// Start on `tile` (clamped by the caller to an existing one).
    pub fn at(tile: usize) -> Self {
        Self {
            focus: Focus::Tile(tile),
        }
    }

    /// Keep the focus on something that exists after the Dock's contents
    /// changed. `false` means there is nothing left to focus.
    pub fn reconcile(&mut self, layout: &impl Layout) -> bool {
        let tiles = layout.tiles();
        if tiles == 0 {
            return false;
        }
        self.focus = match self.focus {
            Focus::Tile(tile) => Focus::Tile(tile.min(tiles - 1)),
            Focus::Preview { tile, window } => {
                let tile = tile.min(tiles - 1);
                match layout.previews(tile) {
                    0 => Focus::Tile(tile),
                    count => Focus::Preview {
                        tile,
                        window: window.min(count - 1),
                    },
                }
            }
        };
        true
    }

    pub fn key(&mut self, key: Key, modifiers: Modifiers, layout: &impl Layout) -> Outcome {
        if modifiers.control || modifiers.alt || modifiers.logo {
            return Outcome::Ignored;
        }
        match self.focus {
            Focus::Tile(tile) => self.tile_key(tile, key, modifiers, layout),
            Focus::Preview { tile, window } => self.preview_key(tile, window, key, layout),
        }
    }

    fn tile_key(
        &mut self,
        tile: usize,
        key: Key,
        modifiers: Modifiers,
        layout: &impl Layout,
    ) -> Outcome {
        let last = layout.tiles().saturating_sub(1);
        let to = |this: &mut Self, target: usize| {
            let target = target.min(last);
            if target == tile {
                return Outcome::Ignored;
            }
            this.focus = Focus::Tile(target);
            Outcome::Moved
        };
        match key {
            Key::Left => to(self, tile.saturating_sub(1)),
            Key::Right => to(self, tile + 1),
            Key::Tab if modifiers.shift => to(self, tile.saturating_sub(1)),
            Key::Tab => to(self, tile + 1),
            Key::Home => to(self, 0),
            Key::End => to(self, last),
            Key::Enter | Key::Space => Outcome::Activate(tile),
            Key::Up | Key::Down if layout.previews(tile) > 0 => {
                self.focus = Focus::Preview { tile, window: 0 };
                Outcome::OpenPreview(tile)
            }
            Key::Other(XK_MENU) => Outcome::Menu(tile),
            Key::Function(10) if modifiers.shift => Outcome::Menu(tile),
            Key::Escape => Outcome::Leave,
            _ => Outcome::Ignored,
        }
    }

    fn preview_key(
        &mut self,
        tile: usize,
        window: usize,
        key: Key,
        layout: &impl Layout,
    ) -> Outcome {
        let count = layout.previews(tile);
        let last = count.saturating_sub(1);
        let to = |this: &mut Self, target: usize| {
            let target = target.min(last);
            if target == window {
                return Outcome::Ignored;
            }
            this.focus = Focus::Preview {
                tile,
                window: target,
            };
            Outcome::Moved
        };
        match key {
            Key::Left => to(self, window.saturating_sub(1)),
            Key::Right => to(self, window + 1),
            Key::Home => to(self, 0),
            Key::End => to(self, last),
            Key::Enter | Key::Space => Outcome::ActivateWindow { tile, window },
            Key::Delete | Key::Backspace => Outcome::CloseWindow { tile, window },
            Key::Down | Key::Escape => {
                self.focus = Focus::Tile(tile);
                Outcome::ClosePreview
            }
            _ => Outcome::Ignored,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tiles with the given number of preview windows each.
    struct Tiles(Vec<usize>);

    impl Layout for Tiles {
        fn tiles(&self) -> usize {
            self.0.len()
        }
        fn previews(&self, tile: usize) -> usize {
            self.0.get(tile).copied().unwrap_or(0)
        }
    }

    const NONE: Modifiers = Modifiers {
        shift: false,
        control: false,
        alt: false,
        logo: false,
    };

    fn press(nav: &mut Navigator, key: Key, layout: &Tiles) -> Outcome {
        nav.key(key, NONE, layout)
    }

    #[test]
    fn arrows_move_between_tiles_and_stop_at_the_ends() {
        let layout = Tiles(vec![0, 2, 0]);
        let mut nav = Navigator::at(0);
        assert_eq!(press(&mut nav, Key::Left, &layout), Outcome::Ignored);
        assert_eq!(press(&mut nav, Key::Right, &layout), Outcome::Moved);
        assert_eq!(nav.focus, Focus::Tile(1));
        assert_eq!(press(&mut nav, Key::End, &layout), Outcome::Moved);
        assert_eq!(nav.focus, Focus::Tile(2));
        assert_eq!(press(&mut nav, Key::Right, &layout), Outcome::Ignored);
        assert_eq!(press(&mut nav, Key::Home, &layout), Outcome::Moved);
        assert_eq!(nav.focus, Focus::Tile(0));
    }

    #[test]
    fn tab_and_shift_tab_walk_the_tiles() {
        let layout = Tiles(vec![0, 0]);
        let mut nav = Navigator::at(0);
        assert_eq!(press(&mut nav, Key::Tab, &layout), Outcome::Moved);
        assert_eq!(nav.focus, Focus::Tile(1));
        let shift = Modifiers {
            shift: true,
            ..NONE
        };
        assert_eq!(nav.key(Key::Tab, shift, &layout), Outcome::Moved);
        assert_eq!(nav.focus, Focus::Tile(0));
    }

    #[test]
    fn enter_and_space_start_the_focused_tile() {
        let layout = Tiles(vec![0, 0]);
        let mut nav = Navigator::at(1);
        assert_eq!(press(&mut nav, Key::Enter, &layout), Outcome::Activate(1));
        assert_eq!(press(&mut nav, Key::Space, &layout), Outcome::Activate(1));
    }

    #[test]
    fn up_opens_previews_only_for_a_tile_with_windows() {
        let layout = Tiles(vec![0, 3]);
        let mut nav = Navigator::at(0);
        assert_eq!(press(&mut nav, Key::Up, &layout), Outcome::Ignored);
        nav.focus = Focus::Tile(1);
        assert_eq!(press(&mut nav, Key::Up, &layout), Outcome::OpenPreview(1));
        assert_eq!(nav.focus, Focus::Preview { tile: 1, window: 0 });
    }

    #[test]
    fn previews_move_activate_close_and_return() {
        let layout = Tiles(vec![3]);
        let mut nav = Navigator {
            focus: Focus::Preview { tile: 0, window: 0 },
        };
        assert_eq!(press(&mut nav, Key::Right, &layout), Outcome::Moved);
        assert_eq!(press(&mut nav, Key::Right, &layout), Outcome::Moved);
        assert_eq!(press(&mut nav, Key::Right, &layout), Outcome::Ignored);
        assert_eq!(
            press(&mut nav, Key::Enter, &layout),
            Outcome::ActivateWindow { tile: 0, window: 2 }
        );
        assert_eq!(
            press(&mut nav, Key::Delete, &layout),
            Outcome::CloseWindow { tile: 0, window: 2 }
        );
        assert_eq!(press(&mut nav, Key::Escape, &layout), Outcome::ClosePreview);
        assert_eq!(nav.focus, Focus::Tile(0));
    }

    #[test]
    fn the_menu_keys_open_the_context_menu_and_escape_leaves() {
        let layout = Tiles(vec![0]);
        let mut nav = Navigator::at(0);
        assert_eq!(
            press(&mut nav, Key::Other(XK_MENU), &layout),
            Outcome::Menu(0)
        );
        let shift = Modifiers {
            shift: true,
            ..NONE
        };
        assert_eq!(nav.key(Key::Function(10), shift, &layout), Outcome::Menu(0));
        assert_eq!(nav.key(Key::Function(10), NONE, &layout), Outcome::Ignored);
        assert_eq!(press(&mut nav, Key::Escape, &layout), Outcome::Leave);
    }

    #[test]
    fn shortcuts_with_control_alt_or_logo_are_not_ours() {
        let layout = Tiles(vec![0, 0]);
        let mut nav = Navigator::at(0);
        for modifiers in [
            Modifiers {
                control: true,
                ..NONE
            },
            Modifiers { alt: true, ..NONE },
            Modifiers { logo: true, ..NONE },
        ] {
            assert_eq!(nav.key(Key::Right, modifiers, &layout), Outcome::Ignored);
        }
        assert_eq!(nav.focus, Focus::Tile(0));
    }

    #[test]
    fn the_focus_follows_a_changed_dock() {
        let mut nav = Navigator {
            focus: Focus::Preview { tile: 2, window: 2 },
        };
        assert!(nav.reconcile(&Tiles(vec![1, 1, 2])));
        assert_eq!(nav.focus, Focus::Preview { tile: 2, window: 1 });
        // The tile lost its windows: back to the tile.
        assert!(nav.reconcile(&Tiles(vec![1, 1, 0])));
        assert_eq!(nav.focus, Focus::Tile(2));
        // Tiles removed: clamp to the last.
        assert!(nav.reconcile(&Tiles(vec![0])));
        assert_eq!(nav.focus, Focus::Tile(0));
        assert!(!nav.reconcile(&Tiles(vec![])));
    }
}
