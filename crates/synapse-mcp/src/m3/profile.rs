use std::collections::BTreeMap;

use super::permissions::{Permission, RequiredPermissions, profile_scope_error, required};
use rmcp::{ErrorData, schemars::JsonSchema};
use serde::{Deserialize, Serialize};
use synapse_core::{
    Backend, PerceptionMode, ProfileBackends, ProfileId, ProfileUseScope, error_codes,
};
use synapse_profiles::{ProfileError, ProfileRuntime};

use crate::m1::mcp_error;

const fn default_include_inactive() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileListParams {
    #[serde(default = "default_include_inactive")]
    #[schemars(default = "default_include_inactive")]
    pub include_inactive: bool,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileActivateParams {
    pub profile_id: ProfileId,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileListResponse {
    pub profiles: Vec<ProfileStatus>,
    pub active_profile_id: Option<ProfileId>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileStatus {
    pub id: ProfileId,
    pub label: String,
    pub use_scope: ProfileUseScope,
    pub mode: PerceptionMode,
    pub detection_model_id: Option<String>,
    pub detection_classes: Vec<String>,
    pub hud_fields: Vec<String>,
    pub keymap_actions: Vec<String>,
    pub backends: ProfileBackendsStatus,
    pub event_extensions: Vec<ProfileEventExtensionStatus>,
    pub matches: Vec<ProfileMatchStatus>,
    pub metadata: BTreeMap<String, String>,
    pub active: bool,
    pub schema_version: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileBackendsStatus {
    pub default: Backend,
    pub keyboard_default: Backend,
    pub mouse_default: Backend,
    pub pad_default: Backend,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileEventExtensionStatus {
    pub name: String,
    pub emits_kind: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileMatchStatus {
    pub exe: Option<String>,
    pub title_regex: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileActivateResponse {
    pub profile_id: ProfileId,
    pub active_profile_id: ProfileId,
    pub previous_active_profile_id: Option<ProfileId>,
    pub changed: bool,
}

#[must_use]
pub fn required_permissions_list(_params: &ProfileListParams) -> RequiredPermissions {
    required([Permission::ReadProfile])
}

#[must_use]
pub fn required_permissions_activate(_params: &ProfileActivateParams) -> RequiredPermissions {
    required([Permission::WriteProfileActive])
}

pub fn list_profiles(
    runtime: &ProfileRuntime,
    params: &ProfileListParams,
) -> Result<ProfileListResponse, ErrorData> {
    let profiles = runtime
        .list(params.include_inactive)
        .map(|profiles| profiles.into_iter().map(ProfileStatus::from).collect())
        .map_err(|error| profile_error(&error))?;
    let active_profile_id = runtime
        .active_profile_id()
        .map_err(|error| profile_error(&error))?;
    Ok(ProfileListResponse {
        profiles,
        active_profile_id,
    })
}

pub fn activate_profile(
    runtime: &ProfileRuntime,
    params: &ProfileActivateParams,
    allow_unknown_profile: bool,
) -> Result<ProfileActivateResponse, ErrorData> {
    let Some(profile) = runtime
        .profile(&params.profile_id)
        .map_err(|error| profile_error(&error))?
    else {
        return Err(mcp_error(
            error_codes::PROFILE_NOT_FOUND,
            format!("profile {} was not found", params.profile_id),
        ));
    };
    if profile.use_scope == ProfileUseScope::Unknown && !allow_unknown_profile {
        tracing::warn!(
            code = error_codes::SAFETY_PROFILE_ACTION_DENIED,
            profile_id = %params.profile_id,
            "profile.action_denied profile_id={} use_scope=unknown",
            params.profile_id
        );
        return Err(profile_scope_error(&params.profile_id));
    }

    let previous_active_profile_id = runtime
        .active_profile_id()
        .map_err(|error| profile_error(&error))?;
    if previous_active_profile_id.as_deref() == Some(params.profile_id.as_str()) {
        return Ok(ProfileActivateResponse {
            profile_id: params.profile_id.clone(),
            active_profile_id: params.profile_id.clone(),
            previous_active_profile_id,
            changed: false,
        });
    }

    runtime
        .activate(&params.profile_id)
        .map_err(|error| profile_error(&error))?;
    let active_profile_id = runtime
        .active_profile_id()
        .map_err(|error| profile_error(&error))?
        .ok_or_else(|| {
            mcp_error(
                error_codes::PROFILE_NOT_FOUND,
                "profile activation did not stick",
            )
        })?;

    Ok(ProfileActivateResponse {
        profile_id: params.profile_id.clone(),
        active_profile_id,
        previous_active_profile_id,
        changed: true,
    })
}

impl From<synapse_profiles::ProfileStatus> for ProfileStatus {
    fn from(value: synapse_profiles::ProfileStatus) -> Self {
        Self {
            id: value.id,
            label: value.label,
            use_scope: value.use_scope,
            mode: value.mode,
            detection_model_id: value.detection_model_id,
            detection_classes: value.detection_classes,
            hud_fields: value.hud_fields,
            keymap_actions: value.keymap_actions,
            backends: ProfileBackendsStatus::from(value.backends),
            event_extensions: value
                .event_extensions
                .into_iter()
                .map(ProfileEventExtensionStatus::from)
                .collect(),
            matches: value
                .matches
                .into_iter()
                .map(ProfileMatchStatus::from)
                .collect(),
            metadata: value.metadata,
            active: value.active,
            schema_version: value.schema_version,
        }
    }
}

impl From<ProfileBackends> for ProfileBackendsStatus {
    fn from(value: ProfileBackends) -> Self {
        Self {
            default: value.default,
            keyboard_default: value.keyboard_default,
            mouse_default: value.mouse_default,
            pad_default: value.pad_default,
        }
    }
}

impl From<synapse_profiles::ProfileEventExtensionStatus> for ProfileEventExtensionStatus {
    fn from(value: synapse_profiles::ProfileEventExtensionStatus) -> Self {
        Self {
            name: value.name,
            emits_kind: value.emits_kind,
        }
    }
}

impl From<synapse_core::ProfileMatch> for ProfileMatchStatus {
    fn from(value: synapse_core::ProfileMatch) -> Self {
        Self {
            exe: value.exe,
            title_regex: value.title_regex,
        }
    }
}

fn profile_error(error: &ProfileError) -> ErrorData {
    mcp_error(error.code(), error.to_string())
}
