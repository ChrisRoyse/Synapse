//! The Linux desktop: windows come from X11 (`windows`), their contents from the
//! AT-SPI accessibility service (`elements`).
//!
//! A browser without an X11 window (headless, or drawing straight to Wayland) still
//! needs a window id for its tabs to belong to; `windows` makes one from its process.

mod bus;
mod elements;
mod events;
mod windows;

pub use elements::{
    append_element_text, chromium_renderer_accessibility_nodes_from_window, click_element_action,
    element_bounding_rect, element_from_point, element_metadata, element_node_at_window_point,
    element_node_from_point, element_scroll_state, element_value, expand_state_of,
    expand_state_of_id, find_by_name_and_pattern, find_by_name_and_pattern_in_window,
    focus_element, focused_element, focused_element_node, focused_element_node_in_window,
    re_resolve, replace_element_text_selection, scroll_element, scroll_element_into_view,
    set_element_text_selection, set_element_value, snapshot, snapshot_element,
    snapshot_focused_window, snapshot_window_for_process, snapshot_window_from_hwnd,
};
pub use events::{
    WinEventSubscription, retained_live_owner_count, subscribe_win_events, uia_worker_readback,
};
pub use windows::{
    WindowBoundsOutcome, chrome_window_id, close_window, current_foreground_context,
    ensure_human_foreground_allows_focus_change, focus_window_with_intent, focused_window,
    foreground_context, foreground_root_identity, forget_chrome_window_id,
    human_notification_state, is_top_level_window, is_window_minimized, is_window_visible,
    millis_since_last_input, remember_chrome_window_id, set_window_bounds, top_level_root_hwnd,
    top_level_window_hwnd_by_name, visible_top_level_window_contexts, window_for_process,
    window_from_hwnd, window_root_identity, window_root_identity_at_point,
};
