//! Verified native group subscriptions (ports of `nativeGroups.ts` and the
//! I/O half of `configuration.ts`).

use std::collections::HashSet;
use std::sync::Arc;

use futures::stream::{self, StreamExt};
use serde::Serialize;

use amaran_mesh::MeshConfig;
use amaran_mesh::configuration::{
    Composition, MeshModel, accepts_composition, accepts_key_refresh_phase, accepts_model_bindings,
    accepts_subscription_change, accepts_subscriptions, check_subscription_change, composition,
    composition_request, key_refresh_phase_request, model_bindings_request, native_group_model,
    parse_key_refresh_phase, parse_model_bindings, parse_subscriptions, select_group_address,
    subscription_change_request, subscriptions_request,
};

use crate::clock::sleep;
use crate::error::{BleError, Result};
use crate::library::{LightingGroup, LocalLibrary, NativeGroup, NativeStatus};
use crate::link::{Accept, MeshLink};
use crate::transport::hex;

/// Sends a configuration read, retrying once after 200 ms.
pub async fn read_configuration(
    link: &dyn MeshLink,
    address: u16,
    request: &[u8],
    accept: impl Fn(&[u8]) -> bool + Send + Sync + Clone + 'static,
) -> Result<Vec<u8>> {
    let mut attempt = 0;
    loop {
        let boxed: Accept = Box::new(accept.clone());
        match link.configuration(address, request, boxed).await {
            Ok(data) => return Ok(data),
            Err(error) if attempt == 1 => return Err(error),
            Err(error) => {
                eprintln!(
                    "Configuration read {} from {address} failed; retrying: {error}",
                    hex(&request[..request.len().min(2)])
                );
                sleep(200, None).await?;
            }
        }
        attempt += 1;
    }
}

pub async fn read_composition(link: &dyn MeshLink, address: u16) -> Result<Composition> {
    let data =
        read_configuration(link, address, &composition_request(), accepts_composition).await?;
    Ok(composition(&data, address)?)
}

pub async fn model_bindings(
    link: &dyn MeshLink,
    address: u16,
    model: MeshModel,
) -> Result<Vec<u16>> {
    let response = read_configuration(
        link,
        address,
        &model_bindings_request(&model),
        move |data| accepts_model_bindings(&model, data),
    )
    .await?;
    Ok(parse_model_bindings(&model, &response)?)
}

pub async fn subscriptions(
    link: &dyn MeshLink,
    address: u16,
    model: MeshModel,
) -> Result<Vec<u16>> {
    let response = read_configuration(link, address, &subscriptions_request(&model), move |data| {
        accepts_subscriptions(&model, data)
    })
    .await?;
    Ok(parse_subscriptions(&model, &response)?)
}

/// Adds or removes a group subscription and verifies it by readback.
pub async fn change_subscription(
    link: &dyn MeshLink,
    address: u16,
    model: MeshModel,
    group: u16,
    remove: bool,
) -> Result<()> {
    let request = subscription_change_request(&model, group, remove)?;
    let accept: Accept = Box::new(move |data| accepts_subscription_change(&model, group, data));
    match link.configuration(address, &request, accept).await {
        Err(error) => {
            let actual = subscriptions(link, address, model).await?;
            if actual.contains(&group) != remove {
                return Ok(());
            }
            Err(BleError::msg(format!(
                "Subscription write did not verify: {error}"
            )))
        }
        Ok(response) => {
            check_subscription_change(&response)?;
            let actual = subscriptions(link, address, model).await?;
            if actual.contains(&group) == remove {
                return Err(BleError::msg("Subscription change did not verify"));
            }
            Ok(())
        }
    }
}

/// Live configuration of one fixture.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Inspection {
    pub key: String,
    pub address: u16,
    pub composition: Composition,
    pub model: MeshModel,
    pub groups: Vec<u16>,
    pub key_refresh_phase: u8,
}

pub struct NativeGroups<'a> {
    pub config: &'a MeshConfig,
    pub link: &'a dyn MeshLink,
    pub library: &'a Arc<LocalLibrary>,
}

impl NativeGroups<'_> {
    pub async fn inspect(&self) -> Result<Vec<Inspection>> {
        let link = self.link;
        let mut futs = Vec::with_capacity(self.config.lights.len());
        for light in &self.config.lights {
            futs.push(async move {
                let data = read_composition(link, light.address).await?;
                let model = native_group_model(&data, light.address);
                let bound = match model {
                    Some(model) => model_bindings(link, light.address, model)
                        .await?
                        .contains(&0),
                    None => false,
                };
                let (Some(model), true) = (model, bound) else {
                    return Err(BleError::msg(format!(
                        "{}: no supported, bound native group model",
                        light.name
                    )));
                };
                let phase_req = key_refresh_phase_request();
                let (groups, phase) = tokio::try_join!(
                    subscriptions(link, light.address, model),
                    read_configuration(link, light.address, &phase_req, accepts_key_refresh_phase)
                )?;
                let key_refresh_phase = parse_key_refresh_phase(&light.name, &phase)?;
                Ok(Inspection {
                    key: light.key.clone(),
                    address: light.address,
                    composition: data,
                    model,
                    groups,
                    key_refresh_phase,
                })
            });
        }
        let mut stream = stream::iter(futs).buffered(crate::controller::MESH_PIPELINE_WIDTH);
        let mut result = Vec::with_capacity(self.config.lights.len());
        while let Some(item) = stream.next().await {
            result.push(item?);
        }
        Ok(result)
    }

    pub async fn enable(&self, key: &str, address: Option<u16>) -> Result<LightingGroup> {
        let group = self.library.group(key)?;
        if group.members.is_empty() {
            return Err(BleError::msg("A native group needs fixture members"));
        }
        if group.native.is_some() {
            return Err(BleError::msg(
                "Group already has native configuration; use sync or disable",
            ));
        }
        let actual = self.inspect().await?;
        if actual.iter().any(|item| item.key_refresh_phase != 0) {
            return Err(BleError::msg(
                "Cannot configure groups during mesh key refresh",
            ));
        }
        let mut used: HashSet<u16> = actual
            .iter()
            .flat_map(|item| item.groups.iter().copied())
            .collect();
        used.extend(
            self.library
                .groups()
                .iter()
                .filter_map(|item| item.native.as_ref().map(|native| native.address)),
        );
        let selected = select_group_address(address, &used)?;
        for member in &group.members {
            if !actual.iter().any(|item| &item.key == member) {
                return Err(BleError::msg(format!("Unknown member {member}")));
            }
        }
        let group = self.library.set_native_group(
            &group.id,
            Some(NativeGroup {
                address: selected,
                status: NativeStatus::Pending,
                managed: actual.iter().map(|item| item.key.clone()).collect(),
            }),
        )?;
        self.sync(&group.id, Some(actual)).await
    }

    pub async fn sync(&self, key: &str, actual: Option<Vec<Inspection>>) -> Result<LightingGroup> {
        let group = self.library.group(key)?;
        let Some(native) = group.native.clone() else {
            return Err(BleError::msg("Group has no native configuration"));
        };
        self.library.set_native_group(
            &group.id,
            Some(NativeGroup {
                status: NativeStatus::Pending,
                ..native.clone()
            }),
        )?;
        let observations = match actual {
            Some(actual) => actual,
            None => self.inspect().await?,
        };
        if observations.iter().any(|item| item.key_refresh_phase != 0) {
            return Err(BleError::msg(
                "Cannot configure groups during mesh key refresh",
            ));
        }
        for member in native.managed.iter().chain(group.members.iter()) {
            if !observations.iter().any(|item| &item.key == member) {
                return Err(BleError::msg(format!(
                    "Native group member {member} is unavailable"
                )));
            }
        }
        for item in &observations {
            if !native.managed.contains(&item.key) && item.groups.contains(&native.address) {
                return Err(BleError::msg(format!(
                    "Unmanaged fixture {} already uses this group address",
                    item.key
                )));
            }
        }
        let mut managed = native.managed.clone();
        for member in &group.members {
            if !managed.contains(member) {
                managed.push(member.clone());
            }
        }
        self.library.set_native_group(
            &group.id,
            Some(NativeGroup {
                address: native.address,
                managed: managed.clone(),
                status: NativeStatus::Pending,
            }),
        )?;
        for item in observations
            .iter()
            .filter(|item| managed.contains(&item.key))
        {
            let desired = group.members.contains(&item.key);
            if item.groups.contains(&native.address) != desired {
                change_subscription(
                    self.link,
                    item.address,
                    item.model,
                    native.address,
                    !desired,
                )
                .await?;
            }
        }
        self.library.set_native_group(
            &group.id,
            Some(NativeGroup {
                address: native.address,
                managed,
                status: NativeStatus::Ready,
            }),
        )
    }

    pub async fn member(&self, key: &str, member: &str, remove: bool) -> Result<LightingGroup> {
        let group = self.library.group(key)?;
        let Some(native) = group.native.clone() else {
            return Err(BleError::msg("Group is not native"));
        };
        if !self.config.lights.iter().any(|light| light.key == member) {
            return Err(BleError::msg(format!("Unknown fixture {member}")));
        }
        self.library.set_native_group(
            &group.id,
            Some(NativeGroup {
                status: NativeStatus::Pending,
                ..native
            }),
        )?;
        self.library.update_group(&group.id, member, remove)?;
        self.sync(&group.id, None).await
    }

    pub async fn disable(&self, key: &str) -> Result<LightingGroup> {
        let group = self.library.group(key)?;
        let Some(native) = group.native.clone() else {
            return Ok(group);
        };
        self.library.set_native_group(
            &group.id,
            Some(NativeGroup {
                status: NativeStatus::Pending,
                ..native.clone()
            }),
        )?;
        let observations = self.inspect().await?;
        if observations.iter().any(|item| item.key_refresh_phase != 0) {
            return Err(BleError::msg(
                "Cannot configure groups during mesh key refresh",
            ));
        }
        for member in &native.managed {
            let item = observations
                .iter()
                .find(|entry| &entry.key == member)
                .ok_or_else(|| {
                    BleError::msg(format!(
                        "Cannot remove subscription from missing fixture {member}"
                    ))
                })?;
            if item.groups.contains(&native.address) {
                change_subscription(self.link, item.address, item.model, native.address, true)
                    .await?;
            }
        }
        self.library.set_native_group(&group.id, None)
    }
}
