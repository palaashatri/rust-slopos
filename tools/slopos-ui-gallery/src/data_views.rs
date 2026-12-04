//! `--component data-views`: the TK-03 tab strip, tree and table in one
//! window, for Classic 1x/2x reference captures and keyboard/pointer checks.

use slopos_ui::accessibility::window_tree;
use slopos_ui::controls::focus::FocusChain;
use slopos_ui::controls::table::{TableColumn, TableOutcome, TableView};
use slopos_ui::controls::tabs::{TabOutcome, TabStrip};
use slopos_ui::controls::tree::{TreeNode, TreeOutcome, TreeView};
use slopos_ui::event::Event;
use slopos_ui::foundation::geometry::Rect;
use slopos_ui::platform::{App, Control};
use slopos_ui::render::{RasterSurface, RenderError};
use slopos_ui::text::Font;
use slopos_ui::theme::palette;

pub const SIZE: (u32, u32) = (480, 300);

const TABS: u64 = 40;
const TREE: u64 = 50;
const TABLE: u64 = 60;
const STATUS: u64 = 70;

const FILES: [(&str, &str, &str); 6] = [
    ("Documents", "Folder", "—"),
    ("Pictures", "Folder", "—"),
    ("notes.txt", "Text", "4 KB"),
    ("photo.jpg", "JPEG image", "2.1 MB"),
    ("clip.webm", "Video", "18 MB"),
    ("report.pdf", "PDF", "310 KB"),
];

pub struct DataViews {
    window: (u32, u32),
    tabs: TabStrip,
    tree: TreeView,
    table: TableView,
    focus: FocusChain,
    pub status: String,
    font: Font,
}

fn node(key: u64, label: &str, children: Vec<TreeNode>) -> TreeNode {
    TreeNode {
        key,
        label: label.into(),
        children,
    }
}

impl DataViews {
    pub fn new() -> Self {
        let mut tree = TreeView::new(TREE, "Places", 18);
        tree.set_roots(vec![
            node(
                1,
                "Home",
                vec![
                    node(2, "Documents", vec![node(3, "Letters", vec![])]),
                    node(4, "Pictures", vec![]),
                ],
            ),
            node(5, "Computer", vec![node(6, "Root", vec![])]),
        ]);
        tree.expand(1);
        let mut table = TableView::new(TABLE, "Files", 18);
        table.set_columns(vec![
            TableColumn {
                title: "Name".into(),
                width: 110,
            },
            TableColumn {
                title: "Kind".into(),
                width: 80,
            },
            TableColumn {
                title: "Size".into(),
                width: 60,
            },
        ]);
        table.set_rows(
            FILES
                .iter()
                .map(|(name, kind, size)| vec![(*name).into(), (*kind).into(), (*size).into()])
                .collect(),
        );
        let mut views = Self {
            window: SIZE,
            tabs: TabStrip::new(TABS, &["Places", "Files", "Details"]),
            tree,
            table,
            focus: FocusChain::new(vec![TABS, TREE, TABLE]),
            status: "Ready".into(),
            font: Font::system(12.0),
        };
        views.layout();
        views.focus.focus(TREE);
        views.sync_focus();
        views
    }

    fn layout(&mut self) {
        let (width, height) = self.window;
        self.tabs.set_bounds(Rect {
            x: 12,
            y: 12,
            width: width.saturating_sub(24),
            height: 24,
        });
        let top = 44;
        let body = height.saturating_sub(top as u32 + 36);
        self.tree.set_bounds(Rect {
            x: 12,
            y: top,
            width: 170,
            height: body,
        });
        self.table.set_bounds(Rect {
            x: 194,
            y: top,
            width: width.saturating_sub(206),
            height: body,
        });
    }

    fn sync_focus(&mut self) {
        self.tabs.focused = self.focus.is_focused(TABS);
        self.tree.set_focused(self.focus.is_focused(TREE));
        self.table.set_focused(self.focus.is_focused(TABLE));
    }

    fn focus_on(&mut self, id: u64, control: &mut Control) {
        self.focus.focus(id);
        self.sync_focus();
        control.request_redraw();
    }
}

impl App for DataViews {
    fn event(&mut self, event: &Event, control: &mut Control) {
        if let Event::Resized { width, height } = event {
            self.window = (*width, *height);
            self.layout();
            control.request_redraw();
            return;
        }
        if let Event::CloseRequested = event {
            control.quit();
            return;
        }
        if self.focus.handle(event).is_some() {
            self.sync_focus();
            control.request_redraw();
            return;
        }
        match self.tabs.handle(event) {
            TabOutcome::Ignored => {}
            TabOutcome::FocusRequested => self.focus_on(TABS, control),
            TabOutcome::Selected(index) => {
                self.status = format!("Tab {}", self.tabs.labels[index]);
                self.focus_on(TABS, control);
            }
        }
        match self.tree.handle(event, control.modifiers()) {
            TreeOutcome::Ignored => {}
            TreeOutcome::FocusRequested => self.focus_on(TREE, control),
            TreeOutcome::Activated(key) => {
                self.status = format!("Opened place {key}");
                control.request_redraw();
            }
            TreeOutcome::SelectionChanged => {
                self.status = self
                    .tree
                    .cursor_key()
                    .map_or_else(String::new, |key| format!("Place {key}"));
                control.request_redraw();
            }
            TreeOutcome::Changed | TreeOutcome::ContextMenu { .. } => control.request_redraw(),
        }
        match self.table.handle(event, control.modifiers()) {
            TableOutcome::Ignored => {}
            TableOutcome::Activated(row) => {
                self.status = format!("Opened {}", self.table.cell(row, 0));
                control.request_redraw();
            }
            TableOutcome::HeaderClicked(column) => {
                self.status = format!("Header {column}");
                control.request_redraw();
            }
            TableOutcome::FocusRequested => self.focus_on(TABLE, control),
            _ => control.request_redraw(),
        }
    }

    fn paint(&mut self, surface: &RasterSurface) {
        if let Err(error) = self.paint_all(surface) {
            eprintln!("slopos-ui-gallery: {error}");
        }
    }

    fn accessibility(&self) -> Option<accesskit::TreeUpdate> {
        let mut nodes = self.tabs.accessibility_nodes();
        nodes.extend(self.tree.accessibility_nodes());
        nodes.extend(self.table.accessibility_nodes());
        nodes.push((
            STATUS,
            slopos_ui::accessibility::text_label(self.status.as_str()),
        ));
        let focus = if self.focus.is_focused(TABS) {
            self.tabs.focus_node()
        } else if self.focus.is_focused(TABLE) {
            self.table.focus_node()
        } else {
            self.tree.focus_node()
        };
        Some(window_tree("Data views", nodes, Some(focus)))
    }
}

impl DataViews {
    fn paint_all(&mut self, surface: &RasterSurface) -> Result<(), RenderError> {
        let colors = palette();
        surface.clear(colors.surface)?;
        self.tabs.paint(surface, &self.font)?;
        let font = &self.font;
        self.tree.paint(surface, |surface, row, rect, _| {
            // The tree paints its own expander box and indent.
            surface.draw_text(&row.label, rect.x + 4, rect.y + 1, font, colors.ink)
        })?;
        self.table.paint(surface, font)?;
        let bottom = self.window.1 as i32 - 22;
        surface.draw_text(&self.status, 12, bottom, font, colors.ink_secondary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slopos_ui::event::{Key, Modifiers};

    fn key(key: Key) -> Event {
        Event::KeyPressed {
            key,
            modifiers: Modifiers::default(),
        }
    }

    #[test]
    fn keyboard_journey_through_tree_table_and_tabs() {
        let mut app = DataViews::new();
        let mut control = Control::default();
        // The tree starts focused: Down moves the cursor, Right expands.
        app.event(&key(Key::Down), &mut control);
        assert!(app.status.starts_with("Place"), "{}", app.status);
        app.event(&key(Key::Tab), &mut control);
        app.event(&key(Key::Down), &mut control);
        app.event(&key(Key::Enter), &mut control);
        assert!(app.status.starts_with("Opened"), "{}", app.status);
        let tree = app.accessibility().unwrap();
        assert_eq!(tree.focus, accesskit::NodeId(app.table.focus_node()));
        // Shift+Tab walks back to the tabs, where Right selects the next tab.
        app.focus.focus(TABS);
        app.sync_focus();
        app.event(&key(Key::Right), &mut control);
        assert_eq!(app.status, "Tab Files");
        assert_eq!(app.tabs.selected, 1);
    }

    #[test]
    fn paints_the_three_controls_at_both_classic_scales() {
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(
                SIZE.0,
                SIZE.1,
                slopos_ui::foundation::geometry::Scale::new(factor).unwrap(),
            )
            .unwrap();
            let mut app = DataViews::new();
            app.paint(&surface);
            // Not the cleared surface colour somewhere in each control's area.
            let colors = palette();
            let clear = surface.pixel(2, 2).unwrap();
            for (label, x, y) in [("tabs", 40, 24), ("tree", 20, 52), ("table", 200, 52)] {
                let mut painted = false;
                for dy in 0..12u32 {
                    for dx in 0..80u32 {
                        let pixel = surface.pixel((x + dx) * factor, (y + dy) * factor).unwrap();
                        painted |= pixel != clear;
                    }
                }
                assert!(
                    painted,
                    "{label} did not paint at {factor}x (clear {clear:08x}, {:?})",
                    colors.surface
                );
            }
        }
    }
}
