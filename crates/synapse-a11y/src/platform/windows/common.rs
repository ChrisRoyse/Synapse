use std::{
    collections::BTreeSet,
    ffi::c_void,
    sync::{Condvar, Mutex, MutexGuard, PoisonError, mpsc},
    thread,
    time::{Duration, Instant},
};

use synapse_core::{
    ElementId, Rect, UiaPattern,
    win32_hwnd::{hwnd_from_wire, hwnd_to_wire},
};
use uiautomation::{
    UIAutomation, UIElement,
    core::UICacheRequest,
    types::{ControlType, ElementMode, TreeScope, UIProperty},
    variants::{Value, Variant},
};
use windows::Win32::{
    Foundation::{HWND, LPARAM},
    System::{
        Com::{
            APTTYPE, APTTYPE_MAINSTA, APTTYPE_MTA, APTTYPE_NA, APTTYPE_STA, APTTYPEQUALIFIER,
            CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoGetApartmentType, CoInitializeEx,
            CoUninitialize,
        },
        Threading::GetCurrentThreadId,
    },
    UI::{
        Accessibility::{CUIAutomation8, IUIAutomation, IUIAutomation2},
        WindowsAndMessaging::EnumThreadWindows,
    },
};
use windows::core::{BOOL, Interface as _};

use crate::{
    A11yError, A11yResult, ComApartmentKind, ElementSearchScope, UiaWorkerReadback,
    ids::runtime_id_hex,
};

type UiaJob = Box<dyn FnOnce(&UIAutomation) + Send + 'static>;

/// Reader threads that are ready for the next job. Every job gets a thread of its own, so
/// a slow or frozen window only delays the caller that asked for it (#2282).
static IDLE_WORKERS: Mutex<Vec<UiaWorker>> = Mutex::new(Vec::new());
/// Ready threads kept for reuse; a burst may use more, and the extra ones end afterwards.
const MAX_IDLE_WORKERS: usize = 8;
/// Windows with a job in progress. One window takes one job at a time: its UI thread
/// answers one call at a time anyway, actions stay in order, and a frozen window can never
/// hold more than one thread.
static BUSY_WINDOWS: Mutex<BTreeSet<isize>> = Mutex::new(BTreeSet::new());
static BUSY_WINDOWS_CHANGED: Condvar = Condvar::new();
const DEFAULT_UIA_WORKER_JOB_TIMEOUT: Duration = Duration::from_secs(10);
const FALLBACK_RUNTIME_ID_PREFIX: &str = "ffffffff";
const FNV64_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV64_PRIME: u64 = 0x0100_0000_01b3;

#[derive(Debug)]
pub(super) struct RuntimeIdHexReadback {
    pub hex: String,
    pub used_fallback: bool,
}

/// One MTA thread with its own UI Automation client. Dropping it ends the thread once its
/// current job, if any, returns.
struct UiaWorker {
    tx: mpsc::Sender<UiaJob>,
}

/// The right to run a job on one window, held by the job itself: a call that is stuck in a
/// frozen window keeps it until Windows gives the call back.
struct WindowTurn(isize);

impl Drop for WindowTurn {
    fn drop(&mut self) {
        busy_windows().remove(&self.0);
        BUSY_WINDOWS_CHANGED.notify_all();
    }
}

fn busy_windows() -> MutexGuard<'static, BTreeSet<isize>> {
    BUSY_WINDOWS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wait_for_window(hwnd: isize, timeout: Duration) -> Option<WindowTurn> {
    let (mut busy, wait) = BUSY_WINDOWS_CHANGED
        .wait_timeout_while(busy_windows(), timeout, |busy| busy.contains(&hwnd))
        .unwrap_or_else(PoisonError::into_inner);
    if wait.timed_out() {
        return None;
    }
    busy.insert(hwnd);
    drop(busy);
    Some(WindowTurn(hwnd))
}

fn idle_workers() -> MutexGuard<'static, Vec<UiaWorker>> {
    IDLE_WORKERS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn take_worker() -> A11yResult<UiaWorker> {
    let idle = idle_workers().pop();
    idle.map_or_else(start_worker, Ok)
}

fn return_worker(worker: UiaWorker) {
    let mut idle = idle_workers();
    if idle.len() < MAX_IDLE_WORKERS {
        idle.push(worker);
    }
}

fn start_worker() -> A11yResult<UiaWorker> {
    let (tx, rx) = mpsc::channel::<UiaJob>();
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("synapse-a11y-uia-mta".to_owned())
        .spawn(move || uia_worker_thread(rx, ready_tx))
        .map_err(|err| A11yError::internal(format!("spawn UIA worker thread failed: {err}")))?;

    let readback = ready_rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|err| A11yError::internal(format!("UIA worker did not initialize: {err}")))??;
    tracing::info!(
        code = "A11Y_UIA_WORKER_READY",
        thread_id = readback.thread_id,
        apartment = ?readback.apartment,
        owned_window_count = readback.owned_window_count,
        "UI Automation worker initialized"
    );
    Ok(UiaWorker { tx })
}

/// By default Windows focuses an element before acting on it, which brings its window in
/// front of the user's. `AutoSetFocus` turns that off.
fn new_automation() -> uiautomation::Result<UIAutomation> {
    let automation: IUIAutomation = unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_ALL) }?;
    unsafe {
        automation
            .cast::<IUIAutomation2>()?
            .SetAutoSetFocus(false)?;
    }
    Ok(automation.into())
}

#[allow(clippy::needless_pass_by_value)]
fn uia_worker_thread(
    rx: mpsc::Receiver<UiaJob>,
    ready: mpsc::SyncSender<A11yResult<UiaWorkerReadback>>,
) {
    let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if init.is_err() {
        let _ = ready.send(Err(A11yError::internal(format!(
            "CoInitializeEx(COINIT_MULTITHREADED) failed: {init:?}"
        ))));
        return;
    }

    match new_automation().map_err(map_uia_error) {
        Ok(automation) => {
            let _ = ready.send(Ok(read_current_worker_state()));
            while let Ok(job) = rx.recv() {
                job(&automation);
            }
            // `automation` is released here, before the apartment closes.
        }
        Err(err) => {
            let _ = ready.send(Err(err));
        }
    }

    unsafe {
        CoUninitialize();
    }
}

/// Runs a job that belongs to no particular window.
pub(super) fn with_automation<T: Send + 'static>(
    action: impl FnOnce(&UIAutomation) -> A11yResult<T> + Send + 'static,
) -> A11yResult<T> {
    with_automation_operation(
        "uia_worker_job",
        None,
        DEFAULT_UIA_WORKER_JOB_TIMEOUT,
        action,
    )
}

/// Runs a job on the window an element id belongs to.
pub(super) fn with_automation_for_element<T: Send + 'static>(
    id: &ElementId,
    action: impl FnOnce(&UIAutomation) -> A11yResult<T> + Send + 'static,
) -> A11yResult<T> {
    with_automation_operation(
        format!("element {id}"),
        element_window(id),
        DEFAULT_UIA_WORKER_JOB_TIMEOUT,
        action,
    )
}

/// The window an element id belongs to. `None` for a malformed id, which the job refuses.
pub(super) fn element_window(id: &ElementId) -> Option<isize> {
    hwnd_from_wire(id.parts().ok()?.hwnd)
}

pub(super) fn with_automation_operation<T: Send + 'static>(
    operation: impl Into<String>,
    window: Option<isize>,
    timeout: Duration,
    action: impl FnOnce(&UIAutomation) -> A11yResult<T> + Send + 'static,
) -> A11yResult<T> {
    let operation = operation.into();
    let run = move || run_job(&operation, window, timeout, action);
    // Waiting for a window must not hold up the async tasks of other agents.
    match tokio::runtime::Handle::try_current().map(|handle| handle.runtime_flavor()) {
        Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(run),
        _ => run(),
    }
}

fn run_job<T: Send + 'static>(
    operation: &str,
    window: Option<isize>,
    timeout: Duration,
    action: impl FnOnce(&UIAutomation) -> A11yResult<T> + Send + 'static,
) -> A11yResult<T> {
    let started = Instant::now();
    let turn = match window {
        Some(hwnd) => Some(wait_for_window(hwnd, timeout).ok_or_else(|| {
            A11yError::uia_worker_timeout(format!(
                "operation={operation} phase=window_busy timeout_ms={} elapsed_ms={} remediation=retry; window 0x{hwnd:x} has not answered an earlier UI Automation call, so it is frozen or very slow; other windows are not affected",
                timeout.as_millis(),
                started.elapsed().as_millis()
            ))
        })?),
        None => None,
    };
    let worker = take_worker()?;
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    worker
        .tx
        .send(Box::new(move |automation| {
            let result = action(automation);
            drop(turn);
            let _ = reply_tx.send(result);
        }))
        .map_err(|err| A11yError::internal(format!("send UIA worker job failed: {err}")))?;
    match reply_rx.recv_timeout(timeout.saturating_sub(started.elapsed())) {
        Ok(result) => {
            return_worker(worker);
            result
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            tracing::warn!(
                code = "A11Y_UIA_WORKER_RETIRED",
                operation,
                "UIA call outlived its deadline; its thread ends when Windows gives the call back"
            );
            Err(A11yError::uia_worker_timeout(format!(
                "operation={operation} phase=worker_reply_recv timeout_ms={} elapsed_ms={} remediation=retry; the window did not answer within the deadline, so it is frozen or very slow; other windows are not affected",
                timeout.as_millis(),
                started.elapsed().as_millis()
            )))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(A11yError::internal(format!(
            "receive UIA worker job failed for operation={operation}: the worker thread stopped while running it"
        ))),
    }
}

pub(super) fn worker_readback() -> A11yResult<UiaWorkerReadback> {
    with_automation(|_automation| Ok(read_current_worker_state()))
}

fn read_current_worker_state() -> UiaWorkerReadback {
    let thread_id = unsafe { GetCurrentThreadId() };
    UiaWorkerReadback {
        thread_id,
        apartment: read_current_apartment(),
        owned_window_count: owned_window_count(thread_id),
    }
}

fn read_current_apartment() -> ComApartmentKind {
    let mut apartment = APTTYPE::default();
    let mut qualifier = APTTYPEQUALIFIER::default();
    if unsafe { CoGetApartmentType(&raw mut apartment, &raw mut qualifier) }.is_err() {
        return ComApartmentKind::Unknown;
    }
    match apartment {
        value if value == APTTYPE_STA => ComApartmentKind::Sta,
        value if value == APTTYPE_MTA => ComApartmentKind::Mta,
        value if value == APTTYPE_NA => ComApartmentKind::Neutral,
        value if value == APTTYPE_MAINSTA => ComApartmentKind::MainSta,
        _ => ComApartmentKind::Unknown,
    }
}

fn owned_window_count(thread_id: u32) -> usize {
    unsafe extern "system" fn enum_window(_hwnd: HWND, lparam: LPARAM) -> BOOL {
        let count = unsafe { &mut *(lparam.0 as *mut usize) };
        *count = count.saturating_add(1);
        BOOL(1)
    }

    let mut count = 0_usize;
    let _ = unsafe {
        EnumThreadWindows(
            thread_id,
            Some(enum_window),
            LPARAM((&raw mut count).cast::<c_void>() as isize),
        )
    };
    count
}

pub(super) fn create_cache_request(
    automation: &UIAutomation,
    depth: u32,
    element_mode: ElementMode,
    tree_view: TreeView,
) -> A11yResult<UICacheRequest> {
    let cache = automation.create_cache_request().map_err(map_uia_error)?;
    for property in [
        UIProperty::RuntimeId,
        UIProperty::BoundingRectangle,
        UIProperty::ProcessId,
        UIProperty::ControlType,
        UIProperty::LocalizedControlType,
        UIProperty::Name,
        UIProperty::HasKeyboardFocus,
        UIProperty::IsKeyboardFocusable,
        UIProperty::IsEnabled,
        UIProperty::AutomationId,
        UIProperty::ClassName,
        UIProperty::IsControlElement,
        UIProperty::IsContentElement,
        UIProperty::IsPassword,
        UIProperty::NativeWindowHandle,
        UIProperty::IsInvokePatternAvailable,
        UIProperty::IsTogglePatternAvailable,
        UIProperty::IsValuePatternAvailable,
        UIProperty::IsSelectionPatternAvailable,
        UIProperty::IsSelectionItemPatternAvailable,
        UIProperty::IsExpandCollapsePatternAvailable,
        UIProperty::IsLegacyIAccessiblePatternAvailable,
        UIProperty::IsScrollPatternAvailable,
        UIProperty::IsScrollItemPatternAvailable,
        UIProperty::IsTextPatternAvailable,
        UIProperty::IsWindowPatternAvailable,
        UIProperty::IsTransformPatternAvailable,
        UIProperty::IsRangeValuePatternAvailable,
        UIProperty::ValueValue,
        UIProperty::RangeValueValue,
    ] {
        cache.add_property(property).map_err(map_uia_error)?;
    }
    let tree_filter = match tree_view {
        TreeView::Control => automation.get_control_view_condition(),
        TreeView::Raw => automation.create_true_condition(),
    }
    .map_err(map_uia_error)?;
    cache.set_tree_filter(tree_filter).map_err(map_uia_error)?;
    let scope = if depth == 0 {
        TreeScope::Element
    } else {
        TreeScope::Subtree
    };
    cache.set_tree_scope(scope).map_err(map_uia_error)?;
    cache
        .set_element_mode(element_mode)
        .map_err(map_uia_error)?;
    Ok(cache)
}
pub(super) fn cached_patterns(element: &UIElement) -> Vec<UiaPattern> {
    let mut patterns = Vec::new();
    push_pattern(
        element,
        &mut patterns,
        UIProperty::IsInvokePatternAvailable,
        UiaPattern::Invoke,
    );
    push_pattern(
        element,
        &mut patterns,
        UIProperty::IsTogglePatternAvailable,
        UiaPattern::Toggle,
    );
    push_pattern(
        element,
        &mut patterns,
        UIProperty::IsValuePatternAvailable,
        UiaPattern::Value,
    );
    push_pattern(
        element,
        &mut patterns,
        UIProperty::IsSelectionPatternAvailable,
        UiaPattern::Selection,
    );
    push_pattern(
        element,
        &mut patterns,
        UIProperty::IsSelectionItemPatternAvailable,
        UiaPattern::SelectionItem,
    );
    push_pattern(
        element,
        &mut patterns,
        UIProperty::IsExpandCollapsePatternAvailable,
        UiaPattern::ExpandCollapse,
    );
    push_pattern(
        element,
        &mut patterns,
        UIProperty::IsLegacyIAccessiblePatternAvailable,
        UiaPattern::LegacyIAccessible,
    );
    push_pattern(
        element,
        &mut patterns,
        UIProperty::IsScrollPatternAvailable,
        UiaPattern::Scroll,
    );
    push_pattern(
        element,
        &mut patterns,
        UIProperty::IsScrollItemPatternAvailable,
        UiaPattern::ScrollItem,
    );
    push_pattern(
        element,
        &mut patterns,
        UIProperty::IsTextPatternAvailable,
        UiaPattern::Text,
    );
    push_pattern(
        element,
        &mut patterns,
        UIProperty::IsWindowPatternAvailable,
        UiaPattern::Window,
    );
    push_pattern(
        element,
        &mut patterns,
        UIProperty::IsTransformPatternAvailable,
        UiaPattern::Transform,
    );
    push_pattern(
        element,
        &mut patterns,
        UIProperty::IsRangeValuePatternAvailable,
        UiaPattern::RangeValue,
    );
    patterns
}

fn push_pattern(
    element: &UIElement,
    patterns: &mut Vec<UiaPattern>,
    property: UIProperty,
    pattern: UiaPattern,
) {
    if cached_bool(element, property) {
        patterns.push(pattern);
    }
}

pub(super) fn cached_bool(element: &UIElement, property: UIProperty) -> bool {
    element
        .get_cached_property_value(property)
        .ok()
        .and_then(|variant| <&Variant as TryInto<bool>>::try_into(&variant).ok())
        .unwrap_or(false)
}

/// On-screen value source-of-truth: prefer the `ValuePattern` string, then the
/// `RangeValuePattern` number. Returns `None` when neither pattern is exposed or
/// the value is empty, so `AccessibleNode.value` stays absent rather than blank.
pub(super) fn cached_value(element: &UIElement) -> Option<String> {
    if cached_bool(element, UIProperty::IsValuePatternAvailable)
        && let Ok(variant) = element.get_cached_property_value(UIProperty::ValueValue)
        && let Ok(text) = variant.get_string()
        && !text.is_empty()
    {
        return Some(text);
    }
    if cached_bool(element, UIProperty::IsRangeValuePatternAvailable)
        && let Ok(variant) = element.get_cached_property_value(UIProperty::RangeValueValue)
        && let Ok(Value::R8(number)) = variant.get_value()
    {
        return Some(format_range_value(number));
    }
    None
}

fn format_range_value(number: f64) -> String {
    if number.fract() == 0.0 && number.abs() < 1e15 {
        format!("{number:.0}")
    } else {
        format!("{number}")
    }
}

pub(super) fn cached_rect(element: &UIElement) -> Rect {
    element.get_cached_bounding_rectangle().map_or(
        Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
        |rect| Rect {
            x: rect.get_left(),
            y: rect.get_top(),
            w: rect.get_right().saturating_sub(rect.get_left()),
            h: rect.get_bottom().saturating_sub(rect.get_top()),
        },
    )
}

pub(super) fn cached_role(element: &UIElement) -> String {
    let localized = element
        .get_cached_localized_control_type()
        .unwrap_or_default();
    if !localized.is_empty() {
        return localized;
    }

    element
        .get_cached_control_type()
        .map_or_else(|_err| "unknown".to_owned(), control_type_name)
}

fn control_type_name(control_type: ControlType) -> String {
    format!("{control_type:?}")
}

pub(super) fn cached_hwnd(element: &UIElement) -> Option<i64> {
    let handle = element.get_cached_native_window_handle().ok()?;
    let raw: isize = handle.into();
    Some(hwnd_to_wire(raw))
}

pub(super) fn non_empty(value: String) -> Option<String> {
    if value.is_empty() { None } else { Some(value) }
}

pub(super) const fn pattern_property(pattern: UiaPattern) -> UIProperty {
    match pattern {
        UiaPattern::Invoke => UIProperty::IsInvokePatternAvailable,
        UiaPattern::Toggle => UIProperty::IsTogglePatternAvailable,
        UiaPattern::Value => UIProperty::IsValuePatternAvailable,
        UiaPattern::Selection => UIProperty::IsSelectionPatternAvailable,
        UiaPattern::SelectionItem => UIProperty::IsSelectionItemPatternAvailable,
        UiaPattern::ExpandCollapse => UIProperty::IsExpandCollapsePatternAvailable,
        UiaPattern::LegacyIAccessible => UIProperty::IsLegacyIAccessiblePatternAvailable,
        UiaPattern::Scroll => UIProperty::IsScrollPatternAvailable,
        UiaPattern::ScrollItem => UIProperty::IsScrollItemPatternAvailable,
        UiaPattern::Text => UIProperty::IsTextPatternAvailable,
        UiaPattern::Window => UIProperty::IsWindowPatternAvailable,
        UiaPattern::Transform => UIProperty::IsTransformPatternAvailable,
        UiaPattern::RangeValue => UIProperty::IsRangeValuePatternAvailable,
    }
}

impl From<ElementSearchScope> for TreeScope {
    fn from(scope: ElementSearchScope) -> Self {
        match scope {
            ElementSearchScope::Children => Self::Children,
            ElementSearchScope::Descendants => Self::Descendants,
            ElementSearchScope::Subtree => Self::Subtree,
        }
    }
}
#[derive(Clone, Copy)]
pub(super) enum TreeView {
    Control,
    Raw,
}

pub(super) fn cached_runtime_id(element: &UIElement) -> A11yResult<Vec<i32>> {
    let value = element
        .get_cached_property_value(UIProperty::RuntimeId)
        .map_err(map_uia_error)?;
    match value.get_value().map_err(map_uia_error)? {
        Value::ArrayI4(items) => Ok(items),
        Value::SAFEARRAY(array) => array.try_into().map_err(map_uia_error),
        other => Err(A11yError::internal(format!(
            "cached RuntimeId had unexpected type {other}"
        ))),
    }
}

pub(super) fn cached_runtime_id_hex_or_fallback(
    element: &UIElement,
    hwnd: i64,
) -> A11yResult<RuntimeIdHexReadback> {
    match cached_runtime_id(element) {
        Ok(runtime_id) => Ok(RuntimeIdHexReadback {
            hex: runtime_id_hex(&runtime_id),
            used_fallback: false,
        }),
        Err(error) if runtime_id_is_unavailable(&error) => Ok(RuntimeIdHexReadback {
            hex: fallback_runtime_id_hex(element, hwnd),
            used_fallback: true,
        }),
        Err(error) => Err(error),
    }
}

pub(super) fn runtime_id_is_unavailable(error: &A11yError) -> bool {
    matches!(
        error,
        A11yError::Internal { detail } if detail.contains("cached RuntimeId had unexpected type EMPTY")
    )
}

pub(super) fn fallback_runtime_id_hex(element: &UIElement, hwnd: i64) -> String {
    let rect = cached_rect(element);
    let mut hash = FNV64_OFFSET_BASIS;
    hash_bytes(&mut hash, &hwnd.to_le_bytes());
    hash_bytes(
        &mut hash,
        &element.get_cached_process_id().unwrap_or(-1).to_le_bytes(),
    );
    hash_bytes(
        &mut hash,
        format!("{:?}", element.get_cached_control_type().ok()).as_bytes(),
    );
    hash_bytes(
        &mut hash,
        element
            .get_cached_classname()
            .unwrap_or_default()
            .as_bytes(),
    );
    hash_bytes(
        &mut hash,
        element
            .get_cached_automation_id()
            .unwrap_or_default()
            .as_bytes(),
    );
    hash_bytes(
        &mut hash,
        element.get_cached_name().unwrap_or_default().as_bytes(),
    );
    hash_bytes(&mut hash, &rect.x.to_le_bytes());
    hash_bytes(&mut hash, &rect.y.to_le_bytes());
    hash_bytes(&mut hash, &rect.w.to_le_bytes());
    hash_bytes(&mut hash, &rect.h.to_le_bytes());
    format!("{FALLBACK_RUNTIME_ID_PREFIX}{hash:016x}")
}

fn hash_bytes(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(FNV64_PRIME);
    }
}

#[allow(clippy::missing_const_for_fn)]
#[allow(clippy::needless_pass_by_value)]
pub(super) fn map_uia_error(err: uiautomation::Error) -> A11yError {
    A11yError::internal(err.to_string())
}
