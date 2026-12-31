//! Calls to applications over the accessibility bus.

use std::{collections::HashMap, future::Future, sync::Mutex, sync::PoisonError, time::Duration};

use futures_util::{
    StreamExt as _,
    future::{Either, select},
    stream,
};
use serde::Deserialize;
use zbus::{
    Connection,
    zvariant::{DynamicType, ObjectPath, OwnedObjectPath, OwnedValue, Type},
};

use crate::{A11yError, A11yResult};

const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const NO_OBJECT: &str = "/org/a11y/atspi/null";
/// One program that stopped answering must not hold up a whole reading for long.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// Calls in flight at once while reading a tree.
pub(super) const PARALLEL_CALLS: usize = 64;

static BUS: Mutex<Option<Connection>> = Mutex::new(None);

/// One accessible object: the program that owns it and its path there.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Deserialize, Type)]
pub(super) struct Object {
    pub owner: String,
    pub path: OwnedObjectPath,
}

/// `AtspiStateType` bits.
pub(super) mod state {
    pub const CHECKED: u32 = 4;
    pub const EDITABLE: u32 = 7;
    pub const ENABLED: u32 = 8;
    pub const EXPANDABLE: u32 = 9;
    pub const EXPANDED: u32 = 10;
    pub const FOCUSABLE: u32 = 11;
    pub const FOCUSED: u32 = 12;
    pub const PRESSED: u32 = 20;
    pub const SELECTABLE: u32 = 22;
    pub const SELECTED: u32 = 23;
    pub const SENSITIVE: u32 = 24;
    pub const SHOWING: u32 = 25;
    pub const CHECKABLE: u32 = 41;
    pub const READ_ONLY: u32 = 43;
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct States(u64);

impl States {
    pub const fn has(self, bit: u32) -> bool {
        self.0 >> bit & 1 == 1
    }

    pub fn any(self, bits: &[u32]) -> bool {
        bits.iter().any(|bit| self.has(*bit))
    }
}

/// Runs bus work to completion on the calling thread.
pub(super) fn wait<T>(work: impl Future<Output = T>) -> T {
    async_io::block_on(work)
}

pub(super) async fn open() -> A11yResult<Connection> {
    let missing = |error: zbus::Error| {
        A11yError::not_available(format!(
            "the Linux accessibility service (at-spi2-core) did not answer: {error}; install at-spi2-core and run Synapse inside the desktop session"
        ))
    };
    let session = Connection::session().await.map_err(missing)?;
    let address: String = session
        .call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.a11y.Bus"),
            "GetAddress",
            &(),
        )
        .await
        .map_err(missing)?
        .body()
        .deserialize()
        .map_err(missing)?;
    // Qt, Chromium and others publish their contents only once somebody asks.
    let asked = session
        .call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.freedesktop.DBus.Properties"),
            "Set",
            &(
                "org.a11y.Status",
                "IsEnabled",
                zbus::zvariant::Value::from(true),
            ),
        )
        .await;
    if let Err(error) = asked {
        tracing::warn!(
            code = "ATSPI_ENABLE_FAILED",
            %error,
            "could not switch on accessibility; some programs may show no contents"
        );
    }
    zbus::connection::Builder::address(address.as_str())
        .map_err(missing)?
        .build()
        .await
        .map_err(missing)
}

pub(super) async fn bus() -> A11yResult<Connection> {
    let shared = BUS.lock().unwrap_or_else(PoisonError::into_inner).clone();
    if let Some(bus) = shared {
        let alive = bus
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetId",
                &(),
            )
            .await;
        if alive.is_ok() {
            return Ok(bus);
        }
    }
    let bus = open().await?;
    *BUS.lock().unwrap_or_else(PoisonError::into_inner) = Some(bus.clone());
    Ok(bus)
}

impl Object {
    pub fn exists(&self) -> bool {
        !self.owner.is_empty() && self.path.as_str() != NO_OBJECT
    }

    /// Calls `interface` (short name) on this object.
    pub async fn call<B, R>(
        &self,
        bus: &Connection,
        interface: &str,
        method: &str,
        body: &B,
    ) -> A11yResult<R>
    where
        B: serde::Serialize + DynamicType + Sync,
        R: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
    {
        let interface = if interface.contains('.') {
            interface.to_owned()
        } else {
            format!("org.a11y.atspi.{interface}")
        };
        let reply = bus.call_method(
            Some(self.owner.as_str()),
            &self.path,
            Some(interface.as_str()),
            method,
            body,
        );
        let timeout = async_io::Timer::after(CALL_TIMEOUT);
        let reply = match select(Box::pin(reply), timeout).await {
            Either::Left((reply, _)) => reply.map_err(|error| self.failed(method, &error))?,
            Either::Right(_) => {
                return Err(A11yError::uia_worker_timeout(format!(
                    "program {} did not answer {method} within {} ms",
                    self.owner,
                    CALL_TIMEOUT.as_millis()
                )));
            }
        };
        let body = reply.body();
        body.deserialize()
            .map_err(|error| A11yError::internal(format!("{interface}.{method} reply: {error}")))
    }

    fn failed(&self, method: &str, error: &zbus::Error) -> A11yError {
        let gone = match error {
            zbus::Error::MethodError(name, ..) => {
                name.ends_with(".UnknownObject")
                    || name.ends_with(".ServiceUnknown")
                    || name.ends_with(".NoReply")
                    || name.ends_with(".NameHasNoOwner")
            }
            _ => false,
        };
        let detail = format!("{method} on {}{}: {error}", self.owner, self.path.as_str());
        if gone {
            A11yError::ElementStale { detail }
        } else {
            A11yError::internal(detail)
        }
    }

    pub async fn property(
        &self,
        bus: &Connection,
        interface: &str,
        name: &str,
    ) -> A11yResult<OwnedValue> {
        self.call(
            bus,
            "org.freedesktop.DBus.Properties",
            "Get",
            &(format!("org.a11y.atspi.{interface}"), name),
        )
        .await
    }

    pub async fn text_property(&self, bus: &Connection, name: &str) -> String {
        self.property(bus, "Accessible", name)
            .await
            .ok()
            .and_then(|value| String::try_from(value).ok())
            .unwrap_or_default()
    }

    pub async fn number(&self, bus: &Connection, interface: &str, name: &str) -> A11yResult<f64> {
        let value = self.property(bus, interface, name).await?;
        f64::try_from(value)
            .map_err(|error| A11yError::internal(format!("{interface}.{name}: {error}")))
    }

    pub async fn states(&self, bus: &Connection) -> A11yResult<States> {
        let words: Vec<u32> = self.call(bus, "Accessible", "GetState", &()).await?;
        let word = |index: usize| u64::from(words.get(index).copied().unwrap_or_default());
        Ok(States(word(0) | word(1) << 32))
    }

    pub async fn role(&self, bus: &Connection) -> A11yResult<String> {
        self.call(bus, "Accessible", "GetRoleName", &()).await
    }

    pub async fn interfaces(&self, bus: &Connection) -> Vec<String> {
        self.call::<_, Vec<String>>(bus, "Accessible", "GetInterfaces", &())
            .await
            .unwrap_or_default()
    }

    pub async fn children(&self, bus: &Connection) -> A11yResult<Vec<Self>> {
        let children: Vec<Self> = self.call(bus, "Accessible", "GetChildren", &()).await?;
        Ok(children.into_iter().filter(Self::exists).collect())
    }

    pub async fn parent(&self, bus: &Connection) -> Option<Self> {
        let value = self.property(bus, "Accessible", "Parent").await.ok()?;
        let (owner, path) = <(String, OwnedObjectPath)>::try_from(value).ok()?;
        Some(Self { owner, path }).filter(Self::exists)
    }

    /// Position on the screen, or relative to the window where the screen position is
    /// not available (Wayland).
    pub async fn area(&self, bus: &Connection) -> A11yResult<(i32, i32, i32, i32)> {
        let area: (i32, i32, i32, i32) = self.call(bus, "Component", "GetExtents", &0_u32).await?;
        // How programs say "not on screen".
        Ok(if area.0 == i32::MIN {
            (0, 0, 0, 0)
        } else {
            area
        })
    }
}

/// The programs on the accessibility bus with their process ids.
pub(super) async fn programs(bus: &Connection) -> A11yResult<HashMap<u32, Vec<Object>>> {
    let registry = Object {
        owner: REGISTRY.to_owned(),
        path: ObjectPath::from_static_str_unchecked(ROOT).into(),
    };
    let found = stream::iter(registry.children(bus).await?)
        .map(|program| async move {
            let pid: Option<u32> = bus
                .call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    "GetConnectionUnixProcessID",
                    &program.owner,
                )
                .await
                .ok()
                .and_then(|reply| reply.body().deserialize().ok());
            pid.map(|pid| (pid, program))
        })
        .buffer_unordered(PARALLEL_CALLS)
        .collect::<Vec<_>>()
        .await;
    let mut by_pid: HashMap<u32, Vec<Object>> = HashMap::new();
    for (pid, program) in found.into_iter().flatten() {
        by_pid.entry(pid).or_default().push(program);
    }
    Ok(by_pid)
}
