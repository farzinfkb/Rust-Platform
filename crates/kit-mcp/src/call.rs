//! Who calls, and what is kept of the call.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use kit_tenant::ScopeId;
use serde_json::Value;
use uuid::Uuid;

type OnCall = Arc<dyn Fn(&CallRecord) + Send + Sync>;

/// The program behind a request. The layer that checks keys puts it into the extensions of the request.
#[derive(Clone)]
#[non_exhaustive]
pub struct Caller {
    /// Its key.
    pub key: Uuid,
    /// Where it works.
    pub workspace: ScopeId,
    /// In whose name.
    pub actor: Uuid,
    /// What it may do.
    pub permissions: Arc<BTreeSet<String>>,
    on_call: Option<OnCall>,
}

impl fmt::Debug for Caller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Caller")
            .field("key", &self.key)
            .field("workspace", &self.workspace)
            .field("actor", &self.actor)
            .finish_non_exhaustive()
    }
}

impl Caller {
    /// A caller whose calls nobody hears of.
    pub fn new(
        key: Uuid,
        workspace: ScopeId,
        actor: Uuid,
        permissions: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        let permissions: BTreeSet<_> = permissions.into_iter().map(Into::into).collect();
        Self {
            key,
            workspace,
            actor,
            permissions: Arc::new(permissions),
            on_call: None,
        }
    }

    /// Tells `hear` of the request twice, before it runs and when it has ended, for the log of the key. A request whose
    /// client leaves is told only once, unless its tool changes something: such a call runs to its end and is told.
    #[must_use]
    pub fn on_call(mut self, hear: impl Fn(&CallRecord) + Send + Sync + 'static) -> Self {
        self.on_call = Some(Arc::new(hear));
        self
    }

    /// Whether it has a permission.
    pub fn has(&self, permission: &str) -> bool {
        self.permissions.contains(permission)
    }

    pub(crate) fn tell(&self, record: &CallRecord) {
        if let Some(hear) = &self.on_call {
            hear(record);
        }
    }
}

/// How a call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    /// Well.
    Ok,
    /// With a preview; nothing was changed.
    Preview,
    /// The key may not do that.
    Denied,
    /// With an error.
    Error,
}

/// What is worth keeping of a call.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct CallRecord {
    /// The method, and the name of the tool. Names that this server does not have are left out.
    pub action: Cow<'static, str>,
    /// What was asked. It can hold personal data; of a prompt it is only the name.
    pub args: Option<Value>,
    /// What was there before the change. It can hold personal data.
    pub before: Option<Value>,
    /// What it was done to.
    pub target_id: Option<String>,
    /// `None`: it has not ended.
    pub outcome: Option<Outcome>,
    /// Why it did not go well.
    pub error_code: Option<Cow<'static, str>>,
}

/// Without what can be personal data.
impl fmt::Debug for CallRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallRecord")
            .field("action", &self.action)
            .field("outcome", &self.outcome)
            .field("error_code", &self.error_code)
            .finish_non_exhaustive()
    }
}

impl CallRecord {
    pub(crate) fn new(action: impl Into<Cow<'static, str>>) -> Self {
        Self {
            action: action.into(),
            args: None,
            before: None,
            target_id: None,
            outcome: None,
            error_code: None,
        }
    }

    pub(crate) fn failed(mut self, code: impl Into<Cow<'static, str>>) -> Self {
        self.outcome = Some(Outcome::Error);
        self.error_code = Some(code.into());
        self
    }
}

#[derive(Default)]
struct Change {
    before: Option<Value>,
    target_id: Option<String>,
    refused_before: bool,
    began: bool,
}

/// What a tool, a resource or a prompt runs with.
#[derive(Clone)]
#[non_exhaustive]
pub struct CallCx {
    /// Who calls.
    pub caller: Caller,
    /// The token that the call has spent. The same call has the same token, which makes it a key for a change that must not
    /// be made twice.
    pub confirm_token: Option<String>,
    change: Arc<Mutex<Change>>,
}

impl fmt::Debug for CallCx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallCx")
            .field("caller", &self.caller)
            .finish_non_exhaustive()
    }
}

impl CallCx {
    pub(crate) fn new(caller: Caller) -> Self {
        Self {
            caller,
            confirm_token: None,
            change: Arc::default(),
        }
    }

    /// Keeps for the record what was there before the change.
    pub fn before(&self, before: Value) {
        self.change().before = Some(before);
    }

    /// Keeps for the record what the change was made to. Without it the record has the argument `id`, if that is a UUID.
    pub fn target(&self, id: impl Into<String>) {
        self.change().target_id = Some(id.into());
    }

    /// Says that the call ends with an error before anything was done, for example because of a limit. The token of its
    /// confirm is good again then. Say it only where that is certain: the same token runs the change once more.
    /// It does not count after [`work_began`](Self::work_began).
    pub fn refused_before_work(&self) {
        self.change().refused_before = true;
    }

    /// Says that something may be done by now. A host that takes several steps in one call says it at the first of them,
    /// so that the refusal of a later one does not make the token good again.
    pub fn work_began(&self) {
        self.change().began = true;
    }

    pub(crate) fn was_refused_before_work(&self) -> bool {
        let change = self.change();
        change.refused_before && !change.began
    }

    pub(crate) fn put_into(&self, record: &mut CallRecord) {
        let mut change = self.change();
        record.before = change.before.take();
        if let Some(id) = change.target_id.take() {
            record.target_id = Some(id);
        }
    }

    fn change(&self) -> std::sync::MutexGuard<'_, Change> {
        self.change.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
