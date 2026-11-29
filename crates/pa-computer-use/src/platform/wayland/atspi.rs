//! AT-SPI observation, focus and element operations, over the accessibility bus.
//!
//! The application is found on the accessibility bus by the niri window's
//! pid, the window's frame by its title. Element positions are
//! window-relative (AT-SPI's WINDOW coordinates: Wayland clients cannot
//! know their global position). A password field (`ROLE_PASSWORD_TEXT`)
//! renders as `password text`, is marked `[secure]`, and its value is never
//! read.

use std::time::{Duration, Instant};

use super::bus::{BusAtSpi, BusNode};
use super::niri::WindowRecord;
use crate::element::{Element, MAX_ACTIONS, MAX_DEPTH, MAX_ELEMENTS, cap};
use crate::pyfmt::repr_float;
use crate::secure::ATSPI_SECURE_ROLE;

/// The states the backend reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the four AT-SPI states the backend reads"
)]
pub(crate) struct States {
    pub showing: bool,
    pub focused: bool,
    pub active: bool,
    pub editable: bool,
}

const MAX_TEXT_READ: i64 = 2000;
const FINGERPRINT_VALUE_CHARS: usize = 200;

/// One bounded depth-first walk's results.
pub(crate) struct Walk<N> {
    pub tree: Vec<Element>,
    pub refs: Vec<N>,
    pub focused_index: Option<usize>,
    pub truncated: bool,
}

/// The accessible-graph logic over one bus.
pub(crate) struct Accessibility {
    pub(crate) bus: BusAtSpi,
}

impl Accessibility {
    fn showing(states: Option<States>) -> bool {
        states.is_none_or(|states| states.showing)
    }

    /// The node's children, skipping unreadable ones.
    pub(crate) fn children(&self, node: &BusNode) -> Vec<BusNode> {
        (0..self.bus.child_count(node).unwrap_or(0))
            .filter_map(|index| self.bus.child(node, index))
            .collect()
    }

    fn focused(&self, node: &BusNode) -> bool {
        self.bus.states(node).is_some_and(|states| states.focused)
    }

    /// The application owned by `pid` on the bus.
    pub(crate) fn application(&self, pid: Option<i64>) -> Option<BusNode> {
        self.bus
            .applications()?
            .into_iter()
            .find(|app| self.bus.process_id(app) == pid && pid.is_some())
    }

    /// The app's top-level accessible that is the niri window: the frame
    /// named like the window (the active one among several); without a
    /// name match, the active frame of a focused window, or an app's only frame.
    pub(crate) fn frame(&self, app: &BusNode, window: &WindowRecord) -> Option<BusNode> {
        let frames = self.children(app);
        if frames.is_empty() {
            return None;
        }
        let title = window
            .get("title")
            .and_then(serde_json::Value::as_str)
            .filter(|title| !title.is_empty());
        let named: Vec<&BusNode> = frames
            .iter()
            .filter(|frame| title.is_some() && self.bus.name(frame).as_deref() == title)
            .collect();
        let active: Vec<&BusNode> = frames
            .iter()
            .filter(|frame| self.bus.states(frame).is_some_and(|states| states.active))
            .collect();
        if let [only] = named[..] {
            return Some(only.clone());
        }
        if let Some(first) = named.first() {
            return Some(
                (*named
                    .iter()
                    .find(|frame| active.contains(frame))
                    .unwrap_or(first))
                .clone(),
            );
        }
        let focused_window = window
            .get("is_focused")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if focused_window && let Some(first) = active.first() {
            return Some((*first).clone());
        }
        if let [only] = &frames[..] {
            return Some(only.clone());
        }
        None
    }

    /// The node's text through the Text interface (the first 2000
    /// characters), `""` when empty, `None` without the interface.
    fn text_value(&self, node: &BusNode) -> Option<String> {
        if !self.bus.has_text(node) {
            return None;
        }
        let count = self.bus.character_count(node).unwrap_or(0);
        if count <= 0 {
            return Some(String::new());
        }
        self.bus.text(node, 0, count.min(MAX_TEXT_READ))
    }

    /// One accessible in the element contract.
    pub(crate) fn describe(&self, node: &BusNode) -> Element {
        let secure = self.bus.is_password(node);
        let role = if secure == Some(true) {
            Some(ATSPI_SECURE_ROLE.to_string())
        } else {
            cap(self.bus.role_name(node))
        };
        let title = cap(self.bus.name(node));
        let mut value = None;
        if secure != Some(true) {
            value = cap(self.text_value(node));
            if value.is_some() && value == title {
                value = None; // labels repeat their name through Text: render it once
            }
            if value.is_none() {
                value = self.bus.current_value(node).map(repr_float);
            }
        }
        let actions = (0..self.bus.action_count(node).unwrap_or(0).min(MAX_ACTIONS))
            .filter_map(|index| self.bus.action_name(node, index))
            .filter(|name| !name.is_empty())
            .collect();
        let (position, size) = match self.bus.extents(node) {
            Some((x, y, width, height)) if width > 0 && height > 0 => (
                Some((f64::from(x), f64::from(y))),
                Some((f64::from(width), f64::from(height))),
            ),
            _ => (None, None),
        };
        Element {
            role,
            title,
            value,
            description: cap(self.bus.description(node)).filter(|text| !text.is_empty()),
            actions,
            position,
            size,
            ..Element::default()
        }
    }

    /// Walk the frame's showing descendants depth-first within the element,
    /// depth and time bounds. Hidden elements (closed menus, hidden tabs)
    /// are skipped with their subtrees.
    pub(crate) fn walk(&self, frame: &BusNode, deadline: Instant) -> Walk<BusNode> {
        let mut walk = Walk {
            tree: Vec::new(),
            refs: Vec::new(),
            focused_index: None,
            truncated: false,
        };
        let mut tree = Vec::new();
        self.walk_into(frame, 1, &mut tree, &mut walk, deadline);
        walk.tree = tree;
        walk
    }

    fn walk_into(
        &self,
        parent: &BusNode,
        depth: usize,
        siblings: &mut Vec<Element>,
        walk: &mut Walk<BusNode>,
        deadline: Instant,
    ) {
        for child in self.children(parent) {
            if walk.refs.len() >= MAX_ELEMENTS || Instant::now() > deadline {
                walk.truncated = true;
                return;
            }
            let states = self.bus.states(&child);
            if !Self::showing(states) {
                continue;
            }
            let mut element = self.describe(&child);
            if states.is_some_and(|states| states.focused) {
                walk.focused_index = Some(walk.refs.len());
            }
            walk.refs.push(child.clone());
            if depth < MAX_DEPTH {
                self.walk_into(&child, depth + 1, &mut element.children, walk, deadline);
            } else if self.bus.child_count(&child).unwrap_or(0) > 0 {
                walk.truncated = true;
            }
            siblings.push(element);
        }
    }

    /// The frames focus can live in: the bound frame plus the app's active
    /// frames (dialogs).
    pub(crate) fn focus_roots(&self, app: &BusNode, window: &WindowRecord) -> Vec<BusNode> {
        let mut roots: Vec<BusNode> = self.frame(app, window).into_iter().collect();
        for candidate in self.children(app) {
            if !roots.contains(&candidate)
                && self
                    .bus
                    .states(&candidate)
                    .is_some_and(|states| states.active)
            {
                roots.push(candidate);
            }
        }
        roots
    }

    /// Search the roots' showing descendants for the focused element:
    /// `(element, complete)`, incomplete when a bound stopped the search.
    pub(crate) fn find_focused(
        &self,
        roots: &[BusNode],
        deadline: Instant,
    ) -> (Option<BusNode>, bool) {
        let mut stack: Vec<BusNode> = roots.iter().rev().cloned().collect();
        let mut seen = 0;
        while let Some(node) = stack.pop() {
            if seen >= MAX_ELEMENTS || Instant::now() > deadline {
                return (None, false);
            }
            seen += 1;
            let states = self.bus.states(&node);
            if !Self::showing(states) {
                continue;
            }
            if states.is_some_and(|states| states.focused) {
                return (Some(node), true);
            }
            let mut children = self.children(&node);
            children.reverse();
            stack.extend(children);
        }
        (None, true)
    }

    /// The live (role, name) as rendered; unreadable reads `(None, None)`.
    pub(crate) fn live_fingerprint(&self, node: &BusNode) -> (Option<String>, Option<String>) {
        if self.bus.available().is_err() {
            return (None, None);
        }
        let Some(secure) = self.bus.is_password(node) else {
            return (None, None);
        };
        let role = if secure {
            Some(ATSPI_SECURE_ROLE.to_string())
        } else {
            cap(self.bus.role_name(node))
        };
        (role, cap(self.bus.name(node)))
    }

    /// The fingerprint tail: the first root's child count and the focused
    /// element's role, name and (only when verifiably not secure) text head.
    pub(crate) fn focus_fingerprint(
        &self,
        roots: &[BusNode],
        budget: Duration,
    ) -> [Option<String>; 4] {
        let count = roots
            .first()
            .and_then(|root| self.bus.child_count(root))
            .map(|count| count.to_string());
        let (focused, _) = self.find_focused(roots, Instant::now() + budget);
        let Some(focused) = focused else {
            return [count, None, None, None];
        };
        let head = if self.bus.is_password(&focused) == Some(false) {
            self.text_value(&focused)
                .map(|text| text.chars().take(FINGERPRINT_VALUE_CHARS).collect())
        } else {
            Some(String::new()) // an unverifiable or secure field's value is never read
        };
        [
            count,
            self.bus.role_name(&focused),
            self.bus.name(&focused),
            head,
        ]
    }

    /// The element's full current text (the uncapped search source).
    pub(crate) fn current_value(&self, node: &BusNode) -> Option<String> {
        if !self.bus.has_text(node) {
            return None;
        }
        let count = self.bus.character_count(node).unwrap_or(0);
        if count <= 0 {
            return Some(String::new());
        }
        self.bus.text(node, 0, count)
    }

    /// Whether the node accepts text writes: `EditableText` plus `EDITABLE`.
    pub(crate) fn is_settable(&self, node: &BusNode) -> bool {
        self.bus.has_editable_text(node)
            && self.bus.states(node).is_some_and(|states| states.editable)
    }

    /// Poll `STATE_FOCUSED` until it holds or `timeout` passes.
    pub(crate) fn wait_focused(&self, node: &BusNode, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.focused(node) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
