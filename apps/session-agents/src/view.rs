//! One agent dialog's logic, separate from the window so it can be tested by
//! sending events. The typed secret leaves only inside `Outcome::Answer`, as a
//! redacted [`Secret`], and the masked fields are never exposed to assistive
//! technology (the toolkit's secret field does that).

use accesskit::{Node, NodeId, Role, TreeId, TreeInfo, TreeUpdate};
use slopos_services::agents::{DialogAnswer, DialogSpec, FieldKind, Secret};
use slopos_ui::controls::dialog::{Dialog, DialogOutcome};
use slopos_ui::event::Event;
use slopos_ui::render::RasterSurface;

/// The dialog's own id; its field and buttons take the ids after it.
pub const DIALOG_ID: u64 = 1;
/// The window's root node, above the dialog.
pub const ROOT_NODE: u64 = 0;
const WIDTH: u32 = 440;

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The event did nothing here.
    Ignored,
    /// The dialog changed (focus, typing); repaint.
    Changed,
    /// The user answered.
    Answer(DialogAnswer),
}

pub struct AgentView {
    dialog: Dialog,
    spec: DialogSpec,
}

impl AgentView {
    pub fn new(spec: &DialogSpec) -> Self {
        let labels: Vec<&str> = if spec.buttons.is_empty() {
            vec!["Cancel"]
        } else {
            spec.buttons.iter().map(String::as_str).collect()
        };
        let mut dialog = Dialog::new(DIALOG_ID, &spec.title, &spec.message, &labels);
        if let Some(field) = &spec.field {
            dialog = match field.kind {
                // A passkey is shown as typed; every other kind is masked.
                FieldKind::Digits => dialog.with_field(&field.label, ""),
                _ => dialog.with_secret_field(&field.label),
            };
        }
        let mut view = Self {
            dialog,
            spec: spec.clone(),
        };
        view.sync_buttons();
        view
    }

    /// Size of the window that shows the dialog, and lay the dialog out in it.
    pub fn layout(&mut self) -> (u32, u32) {
        self.dialog.layout_standalone(WIDTH)
    }

    /// Whether the field's text may be accepted. A dialog with no field always
    /// may.
    fn acceptable(&self) -> bool {
        match (&self.spec.field, self.dialog.field_text()) {
            (Some(field), Some(text)) => field.accepts(text),
            _ => true,
        }
    }

    /// Every button but Cancel waits for acceptable text.
    fn sync_buttons(&mut self) {
        let acceptable = self.acceptable();
        for (index, button) in self.dialog.buttons.iter_mut().enumerate() {
            button.enabled = index == DialogSpec::CANCEL || acceptable;
        }
    }

    pub fn handle(&mut self, event: &Event) -> Outcome {
        let outcome = self.dialog.handle(event);
        self.sync_buttons();
        match outcome {
            DialogOutcome::Ignored => Outcome::Ignored,
            // The fields refuse copy and cut when masked; a passkey is not
            // worth the clipboard either, so these only repaint.
            DialogOutcome::Changed | DialogOutcome::Copy(_) | DialogOutcome::PasteRequested => {
                Outcome::Changed
            }
            DialogOutcome::Chosen { index, text } => {
                if index != DialogSpec::CANCEL && !self.acceptable() {
                    return Outcome::Changed;
                }
                Outcome::Answer(DialogAnswer::Chosen {
                    index,
                    text: text.map(Secret::new),
                })
            }
        }
    }

    pub fn paint(&mut self, surface: &RasterSurface) {
        let _ = self.dialog.paint(surface);
    }

    /// The window's accessibility tree: a window node over the dialog.
    pub fn accessibility(&self) -> TreeUpdate {
        let mut root = Node::new(Role::Window);
        root.set_label(self.spec.title.clone());
        root.set_children(vec![NodeId(DIALOG_ID)]);
        let mut nodes = vec![(NodeId(ROOT_NODE), root)];
        nodes.extend(
            self.dialog
                .accessibility_nodes()
                .into_iter()
                .map(|(id, node)| (NodeId(id), node)),
        );
        TreeUpdate {
            nodes,
            tree: Some(TreeInfo::new(NodeId(ROOT_NODE))),
            tree_id: TreeId::ROOT,
            focus: NodeId(self.dialog.focus_node()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slopos_services::agents::FieldSpec;
    use slopos_ui::event::{Key, Modifiers};

    fn key(key: Key) -> Event {
        Event::KeyPressed {
            key,
            modifiers: Modifiers::default(),
        }
    }

    fn typed(view: &mut AgentView, text: &str) {
        for character in text.chars() {
            view.handle(&key(Key::Character(character)));
        }
    }

    fn spec(kind: FieldKind, min_len: usize, max_len: usize) -> DialogSpec {
        DialogSpec {
            title: "Wi-Fi password".into(),
            message: "Enter the password for Home.".into(),
            buttons: vec!["Cancel".into(), "Connect".into()],
            field: Some(FieldSpec {
                label: "Password".into(),
                kind,
                min_len,
                max_len,
            }),
        }
    }

    fn view(spec: &DialogSpec) -> AgentView {
        let mut view = AgentView::new(spec);
        view.layout();
        view
    }

    fn chosen(index: usize, text: &str) -> Outcome {
        Outcome::Answer(DialogAnswer::Chosen {
            index,
            text: Some(Secret::new(text)),
        })
    }

    #[test]
    fn enter_accepts_a_valid_passphrase_and_returns_the_chosen_button() {
        let mut view = view(&spec(FieldKind::WpaPassphrase, 8, 64));
        typed(&mut view, "correct horse");
        assert_eq!(view.handle(&key(Key::Enter)), chosen(1, "correct horse"));
    }

    #[test]
    fn enter_with_a_too_short_passphrase_keeps_the_dialog_open() {
        let mut view = view(&spec(FieldKind::WpaPassphrase, 8, 64));
        typed(&mut view, "short");
        assert_eq!(view.handle(&key(Key::Enter)), Outcome::Changed);
        typed(&mut view, "er one");
        assert_eq!(view.handle(&key(Key::Enter)), chosen(1, "shorter one"));
    }

    #[test]
    fn the_accept_button_is_disabled_until_the_text_is_acceptable() {
        let mut view = view(&spec(FieldKind::WpaPassphrase, 8, 64));
        assert!(!view.dialog.buttons[1].enabled);
        assert!(view.dialog.buttons[0].enabled, "Cancel is always enabled");
        typed(&mut view, "12345678");
        assert!(view.dialog.buttons[1].enabled);
    }

    #[test]
    fn escape_cancels_even_with_nothing_typed() {
        let mut view = view(&spec(FieldKind::WpaPassphrase, 8, 64));
        assert_eq!(view.handle(&key(Key::Escape)), chosen(0, ""));
    }

    #[test]
    fn a_passkey_field_refuses_letters_and_shows_digits() {
        let mut view = view(&spec(FieldKind::Digits, 6, 6));
        typed(&mut view, "12a3456");
        // The letter is typed but the text is not acceptable as a passkey.
        let outcome = view.handle(&key(Key::Enter));
        assert_ne!(outcome, chosen(1, "12a3456"));
        assert_eq!(outcome, Outcome::Changed);
    }

    #[test]
    fn a_dialog_without_a_field_answers_with_no_text() {
        let spec = DialogSpec {
            title: "Pair".into(),
            message: "Confirm the code 123456.".into(),
            buttons: vec!["Cancel".into(), "Pair".into()],
            field: None,
        };
        let mut view = view(&spec);
        assert_eq!(
            view.handle(&key(Key::Enter)),
            Outcome::Answer(DialogAnswer::Chosen {
                index: 1,
                text: None
            })
        );
    }

    #[test]
    fn a_dialog_with_no_buttons_still_has_a_cancel() {
        let spec = DialogSpec {
            title: "Info".into(),
            message: "Nothing to choose.".into(),
            buttons: Vec::new(),
            field: None,
        };
        let mut view = view(&spec);
        assert_eq!(
            view.handle(&key(Key::Escape)),
            Outcome::Answer(DialogAnswer::Chosen {
                index: 0,
                text: None
            })
        );
    }

    #[test]
    fn masked_text_never_appears_in_the_accessibility_tree() {
        let mut view = view(&spec(FieldKind::WpaPassphrase, 8, 64));
        typed(&mut view, "hunter2hunter2");
        let tree = view.accessibility();
        for (_, node) in &tree.nodes {
            assert!(!format!("{node:?}").contains("hunter2"));
        }
        assert!(tree
            .nodes
            .iter()
            .any(|(_, node)| node.role() == Role::PasswordInput));
    }

    #[test]
    fn the_window_tree_has_a_root_over_the_dialog_and_names_it_by_title() {
        let view = view(&spec(FieldKind::Secret, 1, 16));
        let tree = view.accessibility();
        assert_eq!(tree.nodes[0].0, NodeId(ROOT_NODE));
        assert_eq!(tree.nodes[0].1.label(), Some("Wi-Fi password"));
        assert_eq!(tree.nodes[0].1.children(), &[NodeId(DIALOG_ID)]);
    }
}
