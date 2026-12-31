//! Reading and operating what is inside a window, through AT-SPI.
//!
//! An element id is the window id plus the element's bus address, so finding an
//! element again needs no search.

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    time::{Duration, Instant},
};

use futures_util::{StreamExt as _, stream};
use synapse_core::{
    AccessibleNode, AccessibleSubtree, ElementId, Point, Rect, UiaPattern, element_id,
};
use zbus::{Connection, zvariant::ObjectPath};

use super::{
    bus::{self, Object, PARALLEL_CALLS, States, state},
    windows,
};
use crate::{
    A11yError, A11yResult, ElementClickAction, ElementMetadataReadback, ElementScrollReadback,
    ElementScrollStateReadback, ElementSearchScope, ElementTextInsertReadback,
    ElementTextSelectionReadback, ElementValueReadback, ElementValueSetReadback, ExpandState,
    UIElement,
};

/// Same limits as on Windows: what was read so far is kept and marked truncated.
const NODE_BUDGET: usize = 4000;
const READ_DEADLINE: Duration = Duration::from_millis(1500);
const ALL_LEVELS: u32 = 64;
/// How long a program gets to show the effect of an action.
const EFFECT_WAIT: Duration = Duration::from_millis(600);
const SCROLL_STEP_FRACTION: f64 = 0.1;
/// Programs mark a switched-on control one way or the other.
const ON: &[u32] = &[state::CHECKED, state::PRESSED];

fn id_of(hwnd: i64, object: &Object) -> ElementId {
    use std::fmt::Write as _;
    let address = format!("{}{}", object.owner, object.path.as_str());
    let hex = address.bytes().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    element_id(hwnd, &hex)
}

fn object_of(id: &ElementId) -> A11yResult<(i64, Object)> {
    let invalid = || A11yError::InvalidElementId {
        detail: format!("{id} is not a Linux desktop element"),
    };
    let parts = id.parts().map_err(|_| invalid())?;
    let hex = parts.runtime_id_hex.as_bytes();
    let bytes = hex
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(invalid)?;
    let address = String::from_utf8(bytes).map_err(|_| invalid())?;
    let slash = address.find('/').ok_or_else(invalid)?;
    let path = ObjectPath::try_from(address[slash..].to_owned()).map_err(|_| invalid())?;
    Ok((
        parts.hwnd,
        Object {
            owner: address[..slash].to_owned(),
            path: path.into(),
        },
    ))
}

/// Runs `work` on the element `id` names, after checking that it still exists.
fn on_element<T, F>(
    id: &ElementId,
    work: impl FnOnce(Connection, i64, Object) -> F,
) -> A11yResult<T>
where
    F: Future<Output = A11yResult<T>>,
{
    let (hwnd, object) = object_of(id)?;
    bus::wait(async {
        let bus = bus::bus().await?;
        object.role(&bus).await?;
        work(bus, hwnd, object).await
    })
}

/// Everything read about one element.
struct Element {
    object: Object,
    role: String,
    states: States,
    interfaces: Vec<String>,
    name: String,
    automation_id: String,
    value: Option<String>,
    area: Rect,
    children: Vec<Object>,
}

impl Element {
    async fn read(bus: &Connection, object: Object) -> A11yResult<Self> {
        let (role, states, interfaces, name, automation_id, area, children) = futures_util::join!(
            object.role(bus),
            object.states(bus),
            object.interfaces(bus),
            object.text_property(bus, "Name"),
            object.text_property(bus, "AccessibleId"),
            object.area(bus),
            object.children(bus),
        );
        let role = windows_role(&role?);
        let has = |name: &str| interfaces.iter().any(|known| known.ends_with(name));
        let value = if role == "password" {
            None
        } else if has(".EditableText") || role == "edit" || role == "terminal" {
            text(bus, &object).await.ok()
        } else if has(".Value") {
            object
                .number(bus, "Value", "CurrentValue")
                .await
                .ok()
                .map(|value| value.to_string())
        } else {
            None
        };
        // A label often keeps its words only in its text.
        let name = if name.is_empty() && value.is_none() && has(".Text") {
            text(bus, &object).await.unwrap_or_default()
        } else {
            name
        };
        Ok(Self {
            states: states.unwrap_or_default(),
            area: area.map_or(
                Rect {
                    x: 0,
                    y: 0,
                    w: 0,
                    h: 0,
                },
                |(x, y, w, h)| Rect { x, y, w, h },
            ),
            children: children.unwrap_or_default(),
            object,
            role,
            interfaces,
            name,
            automation_id,
            value,
        })
    }

    fn has(&self, interface: &str) -> bool {
        self.interfaces.iter().any(|known| {
            known
                .strip_suffix(interface)
                .is_some_and(|front| front.ends_with('.'))
        })
    }

    const fn enabled(&self) -> bool {
        self.states.has(state::ENABLED) || self.states.has(state::SENSITIVE)
    }

    /// GTK marks a check box CHECKABLE only in newer versions, so the role counts too.
    fn can_toggle(&self) -> bool {
        self.states.has(state::CHECKABLE)
            || ["check", "toggle", "switch"]
                .iter()
                .any(|word| self.role.contains(word))
    }

    fn editable(&self) -> bool {
        self.has("EditableText")
            && self.states.has(state::EDITABLE)
            && !self.states.has(state::READ_ONLY)
    }

    fn patterns(&self) -> Vec<UiaPattern> {
        let mut patterns = Vec::new();
        if self.has("Action") {
            patterns.push(if self.can_toggle() {
                UiaPattern::Toggle
            } else {
                UiaPattern::Invoke
            });
        }
        for (present, pattern) in [
            (
                self.states.has(state::EXPANDABLE),
                UiaPattern::ExpandCollapse,
            ),
            (
                self.states.has(state::SELECTABLE),
                UiaPattern::SelectionItem,
            ),
            (self.has("Selection"), UiaPattern::Selection),
            (self.has("EditableText"), UiaPattern::Value),
            (self.has("Text"), UiaPattern::Text),
            (self.has("Value"), UiaPattern::RangeValue),
            (self.role == "scroll pane", UiaPattern::Scroll),
        ] {
            if present {
                patterns.push(pattern);
            }
        }
        patterns
    }

    fn node(&self, hwnd: i64, parent: Option<&Object>, depth: u32) -> AccessibleNode {
        AccessibleNode {
            element_id: id_of(hwnd, &self.object),
            parent: parent.map(|parent| id_of(hwnd, parent)),
            name: self.name.clone(),
            role: self.role.clone(),
            automation_id: (!self.automation_id.is_empty()).then(|| self.automation_id.clone()),
            value: self.value.clone().filter(|value| !value.is_empty()),
            bbox: self.area,
            enabled: self.enabled(),
            focused: self.states.has(state::FOCUSED),
            patterns: self.patterns(),
            children_count: u32::try_from(self.children.len()).unwrap_or(u32::MAX),
            depth,
        }
    }
}

/// AT-SPI role names under the names Windows uses, so the same request finds the
/// same kind of control on both systems.
fn windows_role(role: &str) -> String {
    match role {
        "push button" | "push button menu" => "button",
        "entry" | "text" | "spin button" | "editbar" => "edit",
        "password text" => "password",
        "frame" | "window" => "window",
        "page tab" => "tab item",
        "page tab list" => "tab",
        "label" | "static" => "text",
        "radio menu item" | "check menu item" | "tearoff menu item" => "menu item",
        "popup menu" => "menu",
        "icon" => "image",
        "document web" | "document text" | "document frame" | "html container" => "document",
        "table cell" => "data item",
        "tree table" => "tree",
        "panel" | "filler" | "section" | "grouping" => "group",
        other => other,
    }
    .to_owned()
}

async fn text(bus: &Connection, object: &Object) -> A11yResult<String> {
    object.call(bus, "Text", "GetText", &(0_i32, -1_i32)).await
}

/// The accessible object of a window: same process, then same title and size.
async fn window_object(bus: &Connection, hwnd: i64) -> A11yResult<Option<Object>> {
    let window = windows::foreground_context(hwnd)?;
    let programs = bus::programs(bus).await?;
    let mut tops = Vec::new();
    for program in programs.get(&window.pid).into_iter().flatten() {
        tops.extend(program.children(bus).await?);
    }
    let mut best = None;
    for top in tops {
        let (name, area, states) = futures_util::join!(
            top.text_property(bus, "Name"),
            top.area(bus),
            top.states(bus)
        );
        let bounds = window.window_bounds;
        let score = u32::from(name == window.window_title) * 2
            + u32::from(area.is_ok_and(|(_, _, w, h)| {
                (w - bounds.w).abs() <= 64 && (h - bounds.h).abs() <= 64
            }))
            + u32::from(states.is_ok_and(|states| states.has(state::SHOWING)));
        if best.as_ref().is_none_or(|(known, _)| score > *known) {
            best = Some((score, top));
        }
    }
    Ok(best.map(|(_, top)| top))
}

/// Reads a tree level by level, many elements at once.
async fn read_tree(
    bus: &Connection,
    hwnd: i64,
    root: Object,
    depth: u32,
) -> A11yResult<(AccessibleSubtree, Vec<Element>)> {
    let started = Instant::now();
    let root_id = id_of(hwnd, &root);
    let mut nodes = Vec::new();
    let mut elements = Vec::new();
    let mut truncated = false;
    let mut level = vec![(None, root)];
    let mut at = 0;
    while !level.is_empty() {
        let first = at == 0;
        let read = stream::iter(level)
            .map(|(parent, object)| async move { (parent, Element::read(bus, object).await) })
            .buffered(PARALLEL_CALLS)
            .collect::<Vec<(Option<Object>, _)>>()
            .await;
        level = Vec::new();
        for (parent, element) in read {
            let element = match element {
                Ok(element) => element,
                // Only the root has to be there; others may vanish while reading.
                Err(error) if first => return Err(error),
                Err(_) => continue,
            };
            nodes.push(element.node(hwnd, parent.as_ref(), at));
            if at < depth {
                level.extend(
                    element
                        .children
                        .iter()
                        .map(|child| (Some(element.object.clone()), child.clone())),
                );
            }
            elements.push(element);
        }
        let room = NODE_BUDGET.saturating_sub(nodes.len());
        if level.len() > room {
            level.truncate(room);
            truncated = true;
        }
        if !level.is_empty() && started.elapsed() > READ_DEADLINE {
            truncated = true;
            break;
        }
        at += 1;
    }
    let tree = AccessibleSubtree {
        root: root_id,
        nodes: in_reading_order(nodes),
        max_depth: depth,
        truncated,
    };
    Ok((tree, elements))
}

/// Turns the level-by-level list into parents followed by their children.
fn in_reading_order(nodes: Vec<AccessibleNode>) -> Vec<AccessibleNode> {
    let mut children: HashMap<Option<ElementId>, VecDeque<AccessibleNode>> = HashMap::new();
    let total = nodes.len();
    for node in nodes {
        children
            .entry(node.parent.clone())
            .or_default()
            .push_back(node);
    }
    let mut ordered = Vec::with_capacity(total);
    let mut waiting: Vec<AccessibleNode> =
        children.remove(&None).into_iter().flatten().rev().collect();
    while let Some(node) = waiting.pop() {
        if let Some(below) = children.remove(&Some(node.element_id.clone())) {
            waiting.extend(below.into_iter().rev());
        }
        ordered.push(node);
    }
    ordered
}

async fn read_window(bus: &Connection, hwnd: i64, depth: u32) -> A11yResult<AccessibleSubtree> {
    match window_object(bus, hwnd).await? {
        Some(root) => Ok(read_tree(bus, hwnd, root, depth).await?.0),
        None => bare_window(hwnd, depth),
    }
}

/// A window whose program tells the accessibility service nothing: the window itself
/// is all there is to list, and it says so.
fn bare_window(hwnd: i64, depth: u32) -> A11yResult<AccessibleSubtree> {
    let window = windows::foreground_context(hwnd)?;
    let root = element_id(hwnd, "00");
    Ok(AccessibleSubtree {
        root: root.clone(),
        nodes: vec![AccessibleNode {
            element_id: root,
            parent: None,
            name: window.window_title,
            role: "window".to_owned(),
            automation_id: None,
            value: Some(
                "this program does not show its contents to the accessibility service; use a screenshot or read_text".to_owned(),
            ),
            bbox: window.window_bounds,
            enabled: true,
            focused: false,
            patterns: Vec::new(),
            children_count: 0,
            depth: 0,
        }],
        max_depth: depth,
        truncated: true,
    })
}

pub fn snapshot_window_from_hwnd(hwnd: i64, depth: u32) -> A11yResult<AccessibleSubtree> {
    bus::wait(async {
        let bus = bus::bus().await?;
        read_window(&bus, hwnd, depth).await
    })
}

pub fn snapshot_focused_window(depth: u32) -> A11yResult<AccessibleSubtree> {
    snapshot_window_from_hwnd(windows::current_foreground_context()?.hwnd, depth)
}

pub fn snapshot_window_for_process(pid: u32, depth: u32) -> A11yResult<AccessibleSubtree> {
    snapshot_window_from_hwnd(windows::window_of_process(pid)?.hwnd, depth)
}

pub fn snapshot_element(id: &ElementId, depth: u32) -> A11yResult<AccessibleSubtree> {
    on_element(id, |bus, hwnd, object| async move {
        Ok(read_tree(&bus, hwnd, object, depth).await?.0)
    })
}

pub fn focused_element_node_in_window(hwnd: i64) -> A11yResult<Option<AccessibleNode>> {
    // Containers can report focus along with the control inside them.
    Ok(snapshot_window_from_hwnd(hwnd, ALL_LEVELS)?
        .nodes
        .into_iter()
        .filter(|node| node.focused)
        .max_by_key(|node| node.depth))
}

pub fn focused_element_node() -> A11yResult<AccessibleNode> {
    let window = windows::current_foreground_context()?;
    focused_element_node_in_window(window.hwnd)?.ok_or_else(|| A11yError::NoForeground {
        detail: format!("no element has focus in window {:#x}", window.hwnd),
    })
}

pub fn element_node_from_point(point: Point) -> A11yResult<AccessibleNode> {
    let hwnd = windows::window_root_identity_at_point(point.x, point.y)?.root_hwnd;
    element_node_at_window_point(hwnd, point)
}

/// The element of one window at a screen point, even where other windows cover it.
pub fn element_node_at_window_point(hwnd: i64, point: Point) -> A11yResult<AccessibleNode> {
    bus::wait(async {
        let bus = bus::bus().await?;
        let mut object = window_object(&bus, hwnd).await?.ok_or_else(|| {
            A11yError::not_available(format!(
                "the program of window {hwnd:#x} does not show its contents to the accessibility service, so nothing at {},{} can be operated in the background",
                point.x, point.y
            ))
        })?;
        for _ in 0..ALL_LEVELS {
            let below: A11yResult<Object> = object
                .call(
                    &bus,
                    "Component",
                    "GetAccessibleAtPoint",
                    &(point.x, point.y, 0_u32),
                )
                .await;
            match below {
                Ok(below) if below.exists() && below != object => object = below,
                _ => break,
            }
        }
        let element = Element::read(&bus, object).await?;
        let parent = element.object.parent(&bus).await;
        Ok(element.node(hwnd, parent.as_ref(), 0))
    })
}

pub fn find_by_name_and_pattern_in_window(
    hwnd: i64,
    name: String,
    pattern: UiaPattern,
    scope: ElementSearchScope,
) -> A11yResult<Option<AccessibleNode>> {
    let (depth, first) = match scope {
        ElementSearchScope::Children => (1, 1),
        ElementSearchScope::Descendants => (ALL_LEVELS, 1),
        ElementSearchScope::Subtree => (ALL_LEVELS, 0),
    };
    Ok(snapshot_window_from_hwnd(hwnd, depth)?
        .nodes
        .into_iter()
        .find(|node| node.depth >= first && node.name == name && node.patterns.contains(&pattern)))
}

pub fn chromium_renderer_accessibility_nodes_from_window(
    hwnd: i64,
    depth: u32,
    max_nodes: usize,
) -> A11yResult<Vec<AccessibleNode>> {
    let mut nodes = snapshot_window_from_hwnd(hwnd, depth.max(ALL_LEVELS))?.nodes;
    let Some(page) = nodes.iter().position(|node| node.role == "document") else {
        return Ok(Vec::new());
    };
    let level = nodes[page].depth;
    nodes.drain(..page);
    let end = nodes
        .iter()
        .skip(1)
        .position(|node| node.depth <= level)
        .map_or(nodes.len(), |after| after + 1);
    nodes.truncate(end.min(max_nodes));
    Ok(nodes)
}

pub fn element_bounding_rect(id: &ElementId) -> A11yResult<Rect> {
    on_element(id, |bus, _, object| async move {
        let (x, y, w, h) = object.area(&bus).await?;
        Ok(Rect { x, y, w, h })
    })
}

pub fn element_metadata(id: &ElementId) -> A11yResult<ElementMetadataReadback> {
    on_element(id, |bus, _, object| async move {
        let element = Element::read(&bus, object).await?;
        Ok(ElementMetadataReadback {
            enabled: element.enabled(),
            keyboard_focusable: element.states.has(state::FOCUSABLE),
            patterns: element.patterns(),
            automation_id: (!element.automation_id.is_empty()).then_some(element.automation_id),
            name: element.name,
            role: element.role,
            bbox: element.area,
            value: element.value,
        })
    })
}

fn not_enabled(element: &Element) -> A11yError {
    A11yError::ElementNotEnabled {
        detail: format!("{} {:?} is disabled", element.role, element.name),
    }
}

/// Waits until any of `bits` differs from `before`, or the time a program gets is up.
async fn changed_state(bus: &Connection, object: &Object, bits: &[u32], before: bool) -> bool {
    let deadline = Instant::now() + EFFECT_WAIT;
    loop {
        let now = object
            .states(bus)
            .await
            .map_or(before, |states| states.any(bits));
        if now != before || Instant::now() >= deadline {
            return now;
        }
        async_io::Timer::after(Duration::from_millis(15)).await;
    }
}

pub fn click_element_action(id: &ElementId) -> A11yResult<ElementClickAction> {
    let shown = id.to_string();
    on_element(id, |bus, _, object| async move {
        let element = Element::read(&bus, object).await?;
        if !element.enabled() {
            return Err(not_enabled(&element));
        }
        let unsupported = |reason: &str| A11yError::ElementPatternUnsupported {
            detail: format!(
                "element {shown} ({} {:?}) {reason}",
                element.role, element.name
            ),
        };
        let object = &element.object;
        if element.states.has(state::SELECTABLE) && !element.has("Action") {
            return select(&bus, &element)
                .await?
                .ok_or_else(|| unsupported("cannot be selected through its parent"));
        }
        if !element.has("Action") {
            return Err(unsupported("offers no action"));
        }
        let actions: Vec<(String, String, String)> =
            object.call(&bus, "Action", "GetActions", &()).await?;
        // The first action is the ordinary one; menus and focus-only actions are not a click.
        let chosen = [
            "click",
            "press",
            "activate",
            "toggle",
            "jump",
            "expand or contract",
        ]
        .iter()
        .find_map(|wanted| {
            actions
                .iter()
                .position(|(name, ..)| name.eq_ignore_ascii_case(wanted))
        })
        .or_else(|| (!actions.is_empty()).then_some(0))
        .ok_or_else(|| unsupported("lists no actions"))?;
        let done: bool = object
            .call(
                &bus,
                "Action",
                "DoAction",
                &i32::try_from(chosen).unwrap_or(0),
            )
            .await?;
        if !done {
            return Err(A11yError::internal(format!(
                "{} {:?} refused its action {:?}",
                element.role, element.name, actions[chosen].0
            )));
        }
        if element.states.has(state::EXPANDABLE) {
            let before = element.states.has(state::EXPANDED);
            let after = changed_state(&bus, object, &[state::EXPANDED], before).await;
            let (before_state, after_state) = (expanded(before), expanded(after));
            return Ok(if before {
                ElementClickAction::Collapsed {
                    before_state,
                    after_state,
                }
            } else {
                ElementClickAction::Expanded {
                    before_state,
                    after_state,
                }
            });
        }
        if element.can_toggle() {
            let label = |on| if on { "on" } else { "off" }.to_owned();
            let before = element.states.any(ON);
            return Ok(ElementClickAction::Toggled {
                before_state: label(before),
                after_state: label(changed_state(&bus, object, ON, before).await),
            });
        }
        if element.states.has(state::SELECTABLE) {
            let was_selected = element.states.has(state::SELECTED);
            return Ok(ElementClickAction::Selected {
                was_selected,
                is_selected: was_selected
                    || changed_state(&bus, object, &[state::SELECTED], false).await,
            });
        }
        Ok(ElementClickAction::Invoked)
    })
}

/// Selects an item by its place in the list or tab strip that holds it.
async fn select(bus: &Connection, element: &Element) -> A11yResult<Option<ElementClickAction>> {
    let Some(parent) = element.object.parent(bus).await else {
        return Ok(None);
    };
    let index: i32 = element
        .object
        .call(bus, "Accessible", "GetIndexInParent", &())
        .await?;
    let selected: A11yResult<bool> = parent.call(bus, "Selection", "SelectChild", &index).await;
    if !selected.unwrap_or(false) {
        return Ok(None);
    }
    let was_selected = element.states.has(state::SELECTED);
    Ok(Some(ElementClickAction::Selected {
        was_selected,
        is_selected: was_selected
            || changed_state(bus, &element.object, &[state::SELECTED], false).await,
    }))
}

const fn expanded(open: bool) -> ExpandState {
    if open {
        ExpandState::Expanded
    } else {
        ExpandState::Collapsed
    }
}

pub fn expand_state_of_id(id: &ElementId) -> A11yResult<ExpandState> {
    on_element(id, |bus, _, object| async move {
        let states = object.states(&bus).await?;
        if !states.has(state::EXPANDABLE) {
            return Ok(ExpandState::LeafNode);
        }
        Ok(expanded(states.has(state::EXPANDED)))
    })
}

pub fn focus_element(id: &ElementId) -> A11yResult<()> {
    on_element(id, |bus, _, object| async move {
        let taken: bool = object.call(&bus, "Component", "GrabFocus", &()).await?;
        if taken || changed_state(&bus, &object, &[state::FOCUSED], false).await {
            Ok(())
        } else {
            Err(A11yError::internal("the element did not accept focus"))
        }
    })
}

fn utf16_len(text: &str) -> u32 {
    u32::try_from(text.encode_utf16().count()).unwrap_or(u32::MAX)
}

/// AT-SPI counts characters where Windows counts UTF-16 units.
fn utf16_at(text: &str, character: i32) -> u32 {
    let end = usize::try_from(character).unwrap_or(0);
    text.chars()
        .take(end)
        .map(|character| u32::try_from(character.len_utf16()).unwrap_or(1))
        .sum()
}

fn character_at(text: &str, utf16: u32) -> i32 {
    let mut left = utf16;
    let mut count = 0;
    for character in text.chars() {
        let units = u32::try_from(character.len_utf16()).unwrap_or(1);
        if left < units {
            break;
        }
        left -= units;
        count += 1;
    }
    count
}

async fn editable(bus: &Connection, object: Object) -> A11yResult<Element> {
    let element = Element::read(bus, object).await?;
    let what = format!("{} {:?}", element.role, element.name);
    if !element.enabled() {
        return Err(not_enabled(&element));
    }
    if !element.has("EditableText") {
        return Err(A11yError::ElementValueUnsupported {
            detail: format!("{what} does not take text"),
        });
    }
    if !element.editable() {
        return Err(A11yError::ElementValueReadOnly {
            detail: format!("{what} is read-only"),
        });
    }
    Ok(element)
}

/// Text as it stands once it equals `expected` or stops being given time to.
/// A password reads back as dots, so only its length can match.
async fn settled_text(
    bus: &Connection,
    object: &Object,
    expected: &str,
    is_password: bool,
) -> A11yResult<String> {
    let deadline = Instant::now() + EFFECT_WAIT;
    loop {
        let now = text(bus, object).await?;
        let matches = if is_password {
            now.chars().count() == expected.chars().count()
        } else {
            now == expected
        };
        if matches || Instant::now() >= deadline {
            return Ok(now);
        }
        async_io::Timer::after(Duration::from_millis(15)).await;
    }
}

pub fn set_element_value(id: &ElementId, value: &str) -> A11yResult<ElementValueSetReadback> {
    let value = value.to_owned();
    on_element(id, |bus, _, object| async move {
        let element = Element::read(&bus, object).await?;
        if element.enabled() && !element.has("EditableText") && element.has("Value") {
            return set_number(&bus, &element, &value).await;
        }
        let element = editable(&bus, element.object).await?;
        let object = &element.object;
        let is_password = element.role == "password";
        let before = text(&bus, object).await?;
        let done: bool = object
            .call(&bus, "EditableText", "SetTextContents", &value)
            .await?;
        if !done {
            return Err(A11yError::internal(format!(
                "{} {:?} refused the new text",
                element.role, element.name
            )));
        }
        // A password field answers with dots, so only its length can be compared.
        let after = settled_text(&bus, object, &value, is_password).await?;
        let length = |text: &str| is_password.then(|| text.chars().count());
        let shown = |text: &str| {
            if is_password {
                String::new()
            } else {
                text.to_owned()
            }
        };
        Ok(ElementValueSetReadback {
            method: "atspi_editable_text".to_owned(),
            before_value: shown(&before),
            after_value: shown(&after),
            expected_after_value: None,
            is_password,
            before_password_len: length(&before),
            after_password_len: length(&after),
        })
    })
}

async fn set_number(
    bus: &Connection,
    element: &Element,
    value: &str,
) -> A11yResult<ElementValueSetReadback> {
    let object = &element.object;
    let number = value
        .trim()
        .parse::<f64>()
        .map_err(|_| A11yError::ElementValueUnsupported {
            detail: format!(
                "{} {:?} takes a number, not {value:?}",
                element.role, element.name
            ),
        })?;
    let before = object.number(bus, "Value", "CurrentValue").await?;
    set_current_value(bus, object, number).await?;
    let after = object.number(bus, "Value", "CurrentValue").await?;
    Ok(ElementValueSetReadback {
        method: "atspi_value".to_owned(),
        before_value: before.to_string(),
        after_value: after.to_string(),
        expected_after_value: Some(number.to_string()),
        is_password: false,
        before_password_len: None,
        after_password_len: None,
    })
}

async fn set_current_value(bus: &Connection, object: &Object, number: f64) -> A11yResult<()> {
    object
        .call(
            bus,
            "org.freedesktop.DBus.Properties",
            "Set",
            &(
                "org.a11y.atspi.Value",
                "CurrentValue",
                zbus::zvariant::Value::from(number),
            ),
        )
        .await
}

pub fn element_value(id: &ElementId) -> A11yResult<ElementValueReadback> {
    on_element(id, |bus, _, object| async move {
        let element = Element::read(&bus, object).await?;
        let is_password = element.role == "password";
        let (method, value) = if element.has("Text") {
            ("atspi_text", text(&bus, &element.object).await?)
        } else if let Some(value) = element.value.clone() {
            ("atspi_value", value)
        } else {
            return Err(A11yError::ElementValueUnsupported {
                detail: format!("{} {:?} has no text or value", element.role, element.name),
            });
        };
        Ok(ElementValueReadback {
            method: method.to_owned(),
            is_readonly: !element.editable() && !element.has("Value"),
            is_password,
            password_len: is_password.then(|| value.chars().count()),
            value: if is_password { String::new() } else { value },
        })
    })
}

/// Selected characters, or the caret position twice when nothing is selected.
async fn selection(bus: &Connection, object: &Object) -> A11yResult<(i32, i32)> {
    let count: i32 = object.call(bus, "Text", "GetNSelections", &()).await?;
    if count > 0 {
        return object.call(bus, "Text", "GetSelection", &0_i32).await;
    }
    let caret = object.property(bus, "Text", "CaretOffset").await?;
    let caret = i32::try_from(caret)
        .map_err(|error| A11yError::internal(format!("Text.CaretOffset: {error}")))?;
    Ok((caret, caret))
}

pub fn set_element_text_selection(
    id: &ElementId,
    start: u32,
    end: u32,
) -> A11yResult<ElementTextSelectionReadback> {
    on_element(id, |bus, _, object| async move {
        let element = Element::read(&bus, object).await?;
        let object = &element.object;
        if element.role == "password" || !element.has("Text") {
            return Err(A11yError::ElementValueUnsupported {
                detail: format!("{} {:?} has no selectable text", element.role, element.name),
            });
        }
        let content = text(&bus, object).await?;
        let text_len = utf16_len(&content);
        if start > end || end > text_len {
            return Err(A11yError::InvalidElementId {
                detail: format!(
                    "selection {start}..{end} does not fit a text of length {text_len}"
                ),
            });
        }
        let before = selection(&bus, object).await?;
        let wanted = (character_at(&content, start), character_at(&content, end));
        let count: i32 = object.call(&bus, "Text", "GetNSelections", &()).await?;
        let done: bool = if wanted.0 == wanted.1 {
            object
                .call(&bus, "Text", "SetCaretOffset", &wanted.0)
                .await?
        } else if count > 0 {
            object
                .call(&bus, "Text", "SetSelection", &(0_i32, wanted.0, wanted.1))
                .await?
        } else {
            object.call(&bus, "Text", "AddSelection", &wanted).await?
        };
        let after = selection(&bus, object).await?;
        if !done || after != wanted {
            return Err(A11yError::internal(format!(
                "selection {start}..{end} was not taken; it is now {}..{}",
                utf16_at(&content, after.0),
                utf16_at(&content, after.1)
            )));
        }
        Ok(ElementTextSelectionReadback {
            method: "atspi_text".to_owned(),
            text_len,
            requested_start: start,
            requested_end: end,
            before_start: utf16_at(&content, before.0),
            before_end: utf16_at(&content, before.1),
            after_start: utf16_at(&content, after.0),
            after_end: utf16_at(&content, after.1),
        })
    })
}

pub fn replace_element_text_selection(
    id: &ElementId,
    text: &str,
) -> A11yResult<ElementTextInsertReadback> {
    insert(id, text, false)
}

pub fn append_element_text(id: &ElementId, text: &str) -> A11yResult<ElementTextInsertReadback> {
    insert(id, text, true)
}

fn insert(id: &ElementId, added: &str, append: bool) -> A11yResult<ElementTextInsertReadback> {
    let added = added.to_owned();
    on_element(id, |bus, _, object| async move {
        let element = editable(&bus, object).await?;
        let object = &element.object;
        if element.role == "password" {
            return Err(A11yError::ElementValueUnsupported {
                detail: "a password field cannot be read back, so text is not inserted into it; set its whole value instead".to_owned(),
            });
        }
        let before = text(&bus, object).await?;
        let selected = selection(&bus, object).await?;
        let end_of_text = i32::try_from(before.chars().count()).unwrap_or(i32::MAX);
        let (from, to) = if append {
            (end_of_text, end_of_text)
        } else {
            selected
        };
        if from != to {
            let _: bool = object
                .call(&bus, "EditableText", "DeleteText", &(from, to))
                .await?;
        }
        let bytes = i32::try_from(added.len()).unwrap_or(i32::MAX);
        let _: bool = object
            .call(
                &bus,
                "EditableText",
                "InsertText",
                &(from, added.as_str(), bytes),
            )
            .await?;
        let expected = before
            .chars()
            .take(usize::try_from(from).unwrap_or(0))
            .chain(added.chars())
            .chain(before.chars().skip(usize::try_from(to).unwrap_or(0)))
            .collect::<String>();
        let after = settled_text(&bus, object, &expected, false).await?;
        if after != expected {
            return Err(A11yError::internal(format!(
                "{} {:?} holds {} characters after inserting, not the expected {}",
                element.role,
                element.name,
                after.chars().count(),
                expected.chars().count()
            )));
        }
        let now = selection(&bus, object).await?;
        Ok(ElementTextInsertReadback {
            method: "atspi_editable_text".to_owned(),
            mode: if append {
                "append"
            } else {
                "replace_selection"
            }
            .to_owned(),
            before_text_utf16_len: utf16_len(&before),
            after_text_utf16_len: utf16_len(&after),
            requested_text_utf16_len: utf16_len(&added),
            inserted_text_utf16_len: utf16_len(&added),
            expected_after_text_utf16_len: utf16_len(&expected),
            normalized_text: false,
            before_start: utf16_at(&before, selected.0),
            before_end: utf16_at(&before, selected.1),
            replace_start: utf16_at(&before, from),
            replace_end: utf16_at(&before, to),
            after_start: utf16_at(&after, now.0),
            after_end: utf16_at(&after, now.1),
        })
    })
}

/// A scroll bar's place: value, smallest, largest, and how much of the content shows.
struct Bar {
    object: Object,
    value: f64,
    min: f64,
    max: f64,
}

impl Bar {
    async fn read(bus: &Connection, object: Object) -> A11yResult<Self> {
        Ok(Self {
            value: object.number(bus, "Value", "CurrentValue").await?,
            min: object.number(bus, "Value", "MinimumValue").await?,
            max: object.number(bus, "Value", "MaximumValue").await?,
            object,
        })
    }

    fn percent(&self) -> Option<f64> {
        (self.max > self.min)
            .then(|| ((self.value - self.min) / (self.max - self.min) * 100.0).clamp(0.0, 100.0))
    }

    async fn turn(&self, bus: &Connection, steps: i32) -> A11yResult<()> {
        let step = (self.max - self.min) * SCROLL_STEP_FRACTION;
        let to = (self.value + step * f64::from(steps)).clamp(self.min, self.max);
        set_current_value(bus, &self.object, to).await
    }
}

/// The scroll bars around an element: `(horizontal, vertical)`.
async fn bars(bus: &Connection, object: &Object) -> A11yResult<(Option<Bar>, Option<Bar>)> {
    let mut at = Some(object.clone());
    while let Some(pane) = at {
        let mut found = (None, None);
        for child in pane.children(bus).await? {
            if child.role(bus).await? != "scroll bar" {
                continue;
            }
            let (_, _, w, h) = child.area(bus).await.unwrap_or_default();
            let bar = Bar::read(bus, child).await?;
            if w > h {
                found.0 = Some(bar);
            } else {
                found.1 = Some(bar);
            }
        }
        if found.0.is_some() || found.1.is_some() {
            return Ok(found);
        }
        at = pane.parent(bus).await;
    }
    Ok((None, None))
}

async fn scroll_state(
    bus: &Connection,
    object: &Object,
    (across, down): (&Option<Bar>, &Option<Bar>),
) -> A11yResult<ElementScrollStateReadback> {
    let (x, y, w, h) = object.area(bus).await?;
    let percent = |bar: &Option<Bar>| bar.as_ref().and_then(Bar::percent);
    Ok(ElementScrollStateReadback {
        bbox: Rect { x, y, w, h },
        horizontal_scroll_percent: percent(across),
        vertical_scroll_percent: percent(down),
        horizontal_view_size: None,
        vertical_view_size: None,
        horizontally_scrollable: across.as_ref().map(|bar| bar.max > bar.min),
        vertically_scrollable: down.as_ref().map(|bar| bar.max > bar.min),
    })
}

pub fn element_scroll_state(id: &ElementId) -> A11yResult<ElementScrollStateReadback> {
    on_element(id, |bus, _, object| async move {
        let (across, down) = bars(&bus, &object).await?;
        scroll_state(&bus, &object, (&across, &down)).await
    })
}

pub fn scroll_element(id: &ElementId, dy: i32, dx: i32) -> A11yResult<ElementScrollReadback> {
    let shown = id.to_string();
    on_element(id, |bus, _, object| async move {
        let (across, down) = bars(&bus, &object).await?;
        let before = scroll_state(&bus, &object, (&across, &down)).await?;
        let mut calls = 0;
        // A wheel counts upwards, a scroll bar downwards.
        for (bar, steps) in [(&across, dx), (&down, -dy)] {
            if steps == 0 {
                continue;
            }
            let bar = bar
                .as_ref()
                .ok_or_else(|| A11yError::ElementPatternUnsupported {
                    detail: format!("nothing around element {shown} scrolls that way"),
                })?;
            bar.turn(&bus, steps).await?;
            calls += 1;
        }
        let (across, down) = bars(&bus, &object).await?;
        Ok(ElementScrollReadback {
            method: "atspi_scroll_bar".to_owned(),
            before,
            after: scroll_state(&bus, &object, (&across, &down)).await?,
            requested_dy: dy,
            requested_dx: dx,
            scroll_call_count: calls,
        })
    })
}

pub fn scroll_element_into_view(id: &ElementId) -> A11yResult<()> {
    let shown = id.to_string();
    on_element(id, |bus, _, object| async move {
        // 6 = anywhere in view.
        let done: A11yResult<bool> = object.call(&bus, "Component", "ScrollTo", &6_u32).await;
        if matches!(done, Ok(true)) || object.states(&bus).await?.has(state::SHOWING) {
            return Ok(());
        }
        Err(A11yError::ElementPatternUnsupported {
            detail: format!("the program cannot scroll element {shown} into view"),
        })
    })
}

// Windows callers pass element handles around; on Linux an element is always named by
// its id, so these have nothing to act on.

fn by_id_only<T>() -> A11yResult<T> {
    Err(A11yError::internal(
        "elements have no handle on Linux; use the call that takes an element id",
    ))
}

pub fn re_resolve(id: &ElementId) -> A11yResult<UIElement> {
    on_element(id, |_, _, _| async { Ok(UIElement) })
}

pub fn focused_element() -> A11yResult<UIElement> {
    by_id_only()
}

pub fn element_from_point(_point: Point) -> A11yResult<UIElement> {
    by_id_only()
}

pub fn snapshot(_root: &UIElement, _depth: u32) -> A11yResult<AccessibleSubtree> {
    by_id_only()
}

pub fn find_by_name_and_pattern(
    _root: &UIElement,
    _name: &str,
    _pattern: UiaPattern,
    _scope: ElementSearchScope,
) -> A11yResult<Option<AccessibleNode>> {
    by_id_only()
}

pub fn expand_state_of(_element: &UIElement) -> A11yResult<ExpandState> {
    by_id_only()
}
