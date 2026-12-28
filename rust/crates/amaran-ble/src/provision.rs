//! Provisions a new fixture into the existing mesh over PB-GATT and gives it
//! the same AppKey bindings and group subscriptions as a template fixture,
//! without Amaran Desktop.
//!
//! The new entry is validated before anything is sent to the light, and its
//! Device Key is written to `mesh.json` before the keys go out in Provisioning
//! Data, so no failure after that point can lose it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::mpsc;

use amaran_mesh::configuration::{
    Composition, MeshModel, NATIVE_GROUP_MODEL, accepts_subscriptions, parse_subscriptions,
    subscriptions_request,
};
use amaran_mesh::product::{ProductInfo, provisioning_advertisement};
use amaran_mesh::provision::{
    PDU_FAILED, Provisioner, ProvisioningCapabilities, accepts_app_key_status,
    accepts_model_app_status, app_key_add_request, failure_reason, model_app_bind_request,
    status_reason,
};
use amaran_mesh::proxy::{DEFAULT_FRAGMENT_SIZE, ProxyAssembler, proxy_fragments};
use amaran_mesh::storage::{MESH_FILE, atomic_json};
use amaran_mesh::util::decode_hex_key;
use amaran_mesh::{LightModel, MeshConfig, MeshCrypto, MeshLight, SequenceStore, load_mesh_config};

use crate::backend::{BleAdapter, BlePeripheral, MESH_PROVISIONING_SERVICE};
use crate::clock::deadline;
use crate::error::{BleError, Result};
use crate::link::{Accept, MeshLink};
use crate::native_groups::{
    change_subscription, model_bindings, read_composition, read_configuration,
};
use crate::transport::{MeshTransport, hex};

/// SIG Configuration Server/Client: never bound to an AppKey.
fn configuration_model(model: &MeshModel) -> bool {
    model.company.is_none() && model.model <= 1
}

/// AppKey bindings and subscriptions of one model on a template fixture.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPlan {
    pub model: MeshModel,
    pub bound: bool,
    /// Whether the model has a subscription list at all.
    pub subscribable: bool,
    pub groups: Vec<u16>,
}

/// What a template fixture has, element offsets relative to its address.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplatePlan {
    pub key: String,
    pub address: u16,
    pub composition: Composition,
    pub models: Vec<ModelPlan>,
}

#[derive(Debug, Clone)]
pub struct ProvisionOptions {
    /// Device UUID (32 hex characters) or a unique prefix of it.
    pub uuid: String,
    pub key: String,
    pub name: String,
    pub model: LightModel,
    /// Bluetooth address recorded in mesh.json (informational).
    pub mac: String,
    /// Primary unicast address; defaults to the next free one.
    pub address: Option<u16>,
    /// Fixture whose bindings and subscriptions are copied.
    pub template: String,
    /// Groups to subscribe instead of the template's.
    pub groups: Option<Vec<u16>>,
    /// Unicast addresses used by other senders (such as the daemon's source
    /// when provisioning from a second machine); never assigned to the light.
    pub reserved: Vec<u16>,
    pub debug: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvisionReport {
    pub light: MeshLight,
    pub capabilities: ProvisioningCapabilities,
    pub iv_index: u32,
    pub composition: Option<Composition>,
    pub bound: Vec<MeshModel>,
    pub subscribed: Vec<(MeshModel, u16)>,
    pub product: Option<ProductInfo>,
    pub problems: Vec<String>,
    pub mesh_file: PathBuf,
}

fn open_transport(
    directory: &Path,
    config: &MeshConfig,
    adapter: Arc<dyn BleAdapter>,
    debug: bool,
) -> Result<(
    MeshTransport,
    crate::SharedConfig,
    Arc<Mutex<SequenceStore>>,
)> {
    let crypto = MeshCrypto::new(&config.net_key, &config.app_key)?;
    let sequences = Arc::new(Mutex::new(SequenceStore::open(
        directory,
        &hex(crypto.network_id()),
        config.source,
    )?));
    let shared = crate::shared_config(config.clone());
    let transport = MeshTransport::new(shared.clone(), sequences.clone(), adapter, debug)?;
    Ok((transport, shared, sequences))
}

fn connect_retry_delay(transport: &MeshTransport) -> Duration {
    let remaining = crate::transport::retry_remaining(transport.status().next_retry_at);
    let wait_ms = if remaining > 0 {
        (remaining as u64).saturating_add(25).max(2_000)
    } else {
        2_000
    };
    Duration::from_millis(wait_ms)
}

async fn connect(transport: &MeshTransport, attempts: u32) -> Result<()> {
    let mut last = None;
    for attempt in 0..attempts {
        match transport.connect().await {
            Ok(()) => return Ok(()),
            Err(error) => {
                eprintln!("Mesh connect attempt {} failed: {error}", attempt + 1);
                last = Some(error);
                if attempt + 1 < attempts {
                    if transport.status().reset_required {
                        break;
                    }
                    tokio::time::sleep(connect_retry_delay(transport)).await;
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| BleError::msg("Mesh connect failed")))
}

/// Config status codes meaning a model has no subscription list.
const INVALID_MODEL: u8 = 0x02;
const NOT_A_SUBSCRIBE_MODEL: u8 = 0x08;

/// A model's subscriptions, or `None` when the model cannot subscribe. Other
/// failures (timeouts, malformed replies) are errors, not an empty list.
async fn template_subscriptions(
    link: &dyn MeshLink,
    address: u16,
    model: MeshModel,
) -> Result<Option<Vec<u16>>> {
    let response = read_configuration(link, address, &subscriptions_request(&model), move |data| {
        accepts_subscriptions(&model, data)
    })
    .await?;
    match response.get(2) {
        Some(&(INVALID_MODEL | NOT_A_SUBSCRIBE_MODEL)) => Ok(None),
        _ => Ok(Some(parse_subscriptions(&model, &response)?)),
    }
}

/// Reads a template fixture's bindings and subscriptions.
pub async fn read_template(link: &dyn MeshLink, light: &MeshLight) -> Result<TemplatePlan> {
    let composition = read_composition(link, light.address).await?;
    let mut models = Vec::new();
    for model in &composition.models {
        if configuration_model(model) {
            continue;
        }
        // An unreadable binding is not evidence that the model is unbound:
        // fail before provisioning rather than copy an incomplete template.
        let bound = model_bindings(link, light.address, *model)
            .await
            .map_err(|error| {
                BleError::msg(format!(
                    "{}: AppKey bindings of {model:?} could not be read: {error}",
                    light.name
                ))
            })?
            .contains(&0);
        let groups = template_subscriptions(link, light.address, *model)
            .await
            .map_err(|error| {
                BleError::msg(format!(
                    "{}: subscriptions of {model:?} could not be read: {error}",
                    light.name
                ))
            })?;
        let relative = MeshModel {
            element: model.element - light.address,
            ..*model
        };
        models.push(ModelPlan {
            model: relative,
            bound,
            subscribable: groups.is_some(),
            groups: groups.unwrap_or_default(),
        });
    }
    Ok(TemplatePlan {
        key: light.key.clone(),
        address: light.address,
        composition: Composition {
            models: composition
                .models
                .iter()
                .map(|m| MeshModel {
                    element: m.element - light.address,
                    ..*m
                })
                .collect(),
            ..composition
        },
        models,
    })
}

/// Connects to the mesh and reports the template plan without provisioning.
pub async fn inspect_template(
    adapter: Arc<dyn BleAdapter>,
    directory: &Path,
    template: &str,
    debug: bool,
) -> Result<TemplatePlan> {
    let config = load_mesh_config(directory)?;
    let light = config
        .light(template)
        .cloned()
        .ok_or_else(|| BleError::msg(format!("Unknown template fixture {template}")))?;
    let (transport, _, sequences) = open_transport(directory, &config, adapter, debug)?;
    connect(&transport, 3).await?;
    let plan = read_template(&transport, &light).await;
    transport.disconnect().await;
    let _ = sequences.lock().unwrap().close();
    plan
}

struct ProvisioningLink {
    peripheral: Arc<dyn BlePeripheral>,
    notifications: mpsc::UnboundedReceiver<Vec<u8>>,
    assembler: ProxyAssembler,
    without_response: bool,
    debug: bool,
}

impl ProvisioningLink {
    async fn send(&mut self, pdu: &[u8]) -> Result<()> {
        if self.debug {
            eprintln!("PB-GATT TX {}", hex(pdu));
        }
        for fragment in proxy_fragments(3, pdu, DEFAULT_FRAGMENT_SIZE) {
            deadline(
                self.peripheral.write(&fragment, self.without_response),
                3000,
                "PB-GATT write",
            )
            .await?;
        }
        Ok(())
    }

    async fn receive(&mut self, label: &str) -> Result<Vec<u8>> {
        let until = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let fragment = tokio::time::timeout_at(until, self.notifications.recv())
                .await
                .map_err(|_| BleError::msg(format!("Timed out waiting for {label}")))?
                .ok_or_else(|| BleError::msg(format!("Link closed while waiting for {label}")))?;
            if let Some(pdu) = self.assembler.push(&fragment)? {
                if pdu.kind != 3 {
                    continue;
                }
                if self.debug {
                    eprintln!("PB-GATT RX {}", hex(&pdu.data));
                }
                return Ok(pdu.data);
            }
        }
    }
}

/// Finds the one unprovisioned device whose UUID starts with `wanted`. A full
/// 32-digit UUID returns at once; a prefix is only accepted if no other
/// matching device advertises during the whole scan window.
async fn find_device(adapter: &dyn BleAdapter, wanted: &str) -> Result<(String, String)> {
    let wanted = wanted.to_lowercase();
    let exact = wanted.len() == 32;
    let mut advertisements = deadline(
        adapter.start_scan(MESH_PROVISIONING_SERVICE),
        5000,
        "Provisioning scan start",
    )
    .await?;
    let end = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut matches: BTreeMap<String, (String, Option<i16>)> = BTreeMap::new();
    loop {
        tokio::select! {
            () = tokio::time::sleep_until(end) => break,
            advertisement = advertisements.recv() => {
                let Some(advertisement) = advertisement else { break };
                let Some(parsed) = advertisement
                    .service(MESH_PROVISIONING_SERVICE)
                    .and_then(provisioning_advertisement)
                else {
                    continue;
                };
                if parsed.uuid.starts_with(&wanted) {
                    matches.insert(parsed.uuid, (advertisement.id.clone(), advertisement.rssi));
                    if exact {
                        break;
                    }
                }
            }
        }
    }
    deadline(adapter.stop_scan(), 3000, "Provisioning scan stop").await?;
    match matches.len() {
        0 => Err(BleError::msg(format!(
            "No unprovisioned device with UUID {wanted} is advertising nearby"
        ))),
        1 => {
            let (uuid, (id, rssi)) = matches.into_iter().next().expect("one match");
            eprintln!(
                "Found unprovisioned device {uuid} ({} dBm)",
                rssi.map_or_else(|| "?".into(), |r| r.to_string())
            );
            Ok((id, uuid))
        }
        _ => Err(BleError::msg(format!(
            "UUID prefix {wanted} matches several unprovisioned devices ({}); give more digits",
            matches.into_keys().collect::<Vec<_>>().join(", ")
        ))),
    }
}

/// How far a failed provisioning exchange got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Nothing that commits the light was sent.
    BeforeData,
    /// Provisioning Data was sent and the light explicitly refused it.
    Rejected,
    /// Provisioning Data was sent; whether the light applied it is unknown.
    DataSent,
}

/// Runs the PB-GATT exchange and returns the capabilities and Device Key.
/// `persist` receives the Device Key before Provisioning Data is sent, and a
/// light with more than `elements` elements is refused before then.
#[allow(clippy::too_many_arguments)]
async fn run_provisioning(
    adapter: &dyn BleAdapter,
    id: &str,
    net_key: &[u8; 16],
    iv_index: u32,
    address: u16,
    elements: u16,
    debug: bool,
    persist: &mut (dyn FnMut([u8; 16]) -> Result<()> + Send),
) -> std::result::Result<(ProvisioningCapabilities, [u8; 16]), (Stage, BleError)> {
    let before = |error: BleError| (Stage::BeforeData, error);
    let peripheral = adapter.peripheral(id).await.map_err(before)?;
    deadline(peripheral.connect(), 15_000, "BLE connect")
        .await
        .map_err(before)?;
    let result = async {
        let exchange = async {
            let characteristics = deadline(
                peripheral.discover_provisioning(),
                10_000,
                "BLE service discovery",
            )
            .await?;
            let notifications = peripheral.subscribe().await?;
            let mut link = ProvisioningLink {
                peripheral: peripheral.clone(),
                notifications,
                assembler: ProxyAssembler::new(),
                without_response: !characteristics.supports_write_with_response,
                debug,
            };
            let mut provisioner = Provisioner::new();
            // A 5 s attention timer makes the fixture blink while it is provisioned.
            link.send(&provisioner.invite(5)).await?;
            let capabilities = link.receive("Provisioning Capabilities").await?;
            let start = provisioner.on_capabilities(&capabilities)?;
            let capabilities = provisioner.capabilities().expect("parsed capabilities");
            eprintln!(
                "Capabilities: {} element(s), algorithms 0x{:04x}, static OOB {}, output OOB {}, input OOB {}",
                capabilities.elements,
                capabilities.algorithms,
                capabilities.static_oob_type,
                capabilities.output_oob_size,
                capabilities.input_oob_size
            );
            // The light takes one address per element; the checked range is `elements`.
            if u16::from(capabilities.elements) > elements {
                return Err(BleError::msg(format!(
                    "The light has {} elements; at most {elements} are supported, starting at \
                     address {address}",
                    capabilities.elements
                )));
            }
            link.send(&start).await?;
            let public_key = provisioner.public_key();
            link.send(&public_key).await?;
            let device_key = link.receive("device Public Key").await?;
            let confirmation = provisioner.on_public_key(&device_key)?;
            link.send(&confirmation).await?;
            let device_confirmation = link.receive("Provisioning Confirmation").await?;
            let random = provisioner.on_confirmation(&device_confirmation)?;
            link.send(&random).await?;
            let device_random = link.receive("Provisioning Random").await?;
            provisioner.on_random(&device_random)?;
            let device_key = provisioner.device_key().expect("derived device key");
            // Save the key before the light can commit to the mesh.
            persist(device_key)?;
            let data = provisioner.data(net_key, iv_index, false, address)?;
            Ok::<_, BleError>((link, provisioner, capabilities, device_key, data))
        }
        .await;
        let (mut link, provisioner, capabilities, device_key, data) = exchange.map_err(before)?;
        link.send(&data)
            .await
            .map_err(|error| (Stage::DataSent, error))?;
        let complete = link
            .receive("Provisioning Complete")
            .await
            .map_err(|error| (Stage::DataSent, error))?;
        if complete.first() == Some(&PDU_FAILED) {
            return Err((
                Stage::Rejected,
                BleError::msg(format!(
                    "Provisioning failed: {}",
                    failure_reason(complete.get(1).copied().unwrap_or(0))
                )),
            ));
        }
        provisioner
            .on_complete(&complete)
            .map_err(|error| (Stage::DataSent, error.into()))?;
        Ok((capabilities, device_key))
    }
    .await;
    let _ = deadline(peripheral.disconnect(), 5000, "BLE disconnect").await;
    result
}

/// Template models (relative) that receive explicitly requested groups: the
/// ones the template subscribes to any group, plus its subscribable native
/// group model.
fn group_targets(plan: &TemplatePlan) -> Vec<MeshModel> {
    plan.models
        .iter()
        .filter(|item| {
            item.subscribable
                && (!item.groups.is_empty()
                    || (item.model.company.is_none() && item.model.model == NATIVE_GROUP_MODEL))
        })
        .map(|item| item.model)
        .collect()
}

/// Unicast addresses mesh.json accounts for per fixture (its validator checks
/// `address` and `address + 1`). Lights with more elements are refused.
const FIXTURE_ADDRESSES: u16 = 2;

fn next_address(config: &MeshConfig, elements: u16, reserved: &[u16]) -> Result<u16> {
    let mut candidate = config
        .lights
        .iter()
        .map(|light| light.address + 2)
        .max()
        .unwrap_or(2);
    while let Some(taken) = reserved_in(config, reserved, candidate, elements) {
        candidate = taken + 1;
    }
    if u32::from(candidate) + u32::from(elements) > 0x7fff {
        return Err(BleError::msg("No unicast address range is free"));
    }
    Ok(candidate)
}

/// The first source or reserved address inside `address..address + elements`.
fn reserved_in(config: &MeshConfig, reserved: &[u16], address: u16, elements: u16) -> Option<u16> {
    let range = u32::from(address)..u32::from(address) + u32::from(elements);
    std::iter::once(config.source)
        .chain(reserved.iter().copied())
        .filter(|a| range.contains(&u32::from(*a)))
        .min()
}

async fn configure(
    link: &dyn MeshLink,
    plan: &TemplatePlan,
    address: u16,
    groups: Option<&[u16]>,
    app_key: &[u8; 16],
    report: &mut ProvisionReport,
) -> Result<()> {
    let composition = read_composition(link, address).await?;
    let relative: BTreeSet<_> = composition
        .models
        .iter()
        .map(|m| (m.element - address, m.model, m.company))
        .collect();
    let template: BTreeSet<_> = plan
        .composition
        .models
        .iter()
        .map(|m| (m.element, m.model, m.company))
        .collect();
    if relative != template {
        report.problems.push(format!(
            "Composition differs from template {}; only shared models were configured",
            plan.key
        ));
    }
    report.composition = Some(composition.clone());

    let mut added = None;
    for attempt in 0..3 {
        let accept: Accept = Box::new(accepts_app_key_status);
        match link
            .configuration(address, &app_key_add_request(app_key), accept)
            .await
        {
            Ok(response) => {
                added = Some(response);
                break;
            }
            Err(error) => eprintln!("AppKey Add attempt {} failed: {error}", attempt + 1),
        }
    }
    let response = added.ok_or_else(|| BleError::msg("AppKey Add got no status"))?;
    // 0x06 (Key Index Already Stored) is success when retrying.
    if response[2] != 0 && response[2] != 6 {
        return Err(BleError::msg(format!(
            "AppKey Add failed: {}",
            status_reason(response[2])
        )));
    }
    eprintln!("AppKey added");

    let explicit_targets = group_targets(plan);
    if groups.is_some_and(|groups| !groups.is_empty()) && explicit_targets.is_empty() {
        report
            .problems
            .push("No subscribable model on the template for --groups".to_owned());
    }
    for item in &plan.models {
        let model = MeshModel {
            element: item.model.element + address,
            ..item.model
        };
        if !composition.models.contains(&model) {
            continue;
        }
        if item.bound {
            let accept_model = model;
            let mut status = None;
            for _ in 0..3 {
                let accept: Accept =
                    Box::new(move |data| accepts_model_app_status(&accept_model, data));
                if let Ok(response) = link
                    .configuration(address, &model_app_bind_request(&model), accept)
                    .await
                {
                    status = Some(response[2]);
                    break;
                }
            }
            match status {
                Some(0) => {
                    eprintln!("Bound AppKey to {model:?}");
                    report.bound.push(model);
                }
                Some(code) => report
                    .problems
                    .push(format!("Bind {model:?}: {}", status_reason(code))),
                None => report.problems.push(format!("Bind {model:?}: no status")),
            }
        }
        let wanted: Vec<u16> = match groups {
            Some(groups) if explicit_targets.contains(&item.model) => groups.to_vec(),
            Some(_) => Vec::new(),
            None => item.groups.clone(),
        };
        for group in wanted {
            match change_subscription(link, address, model, group, false).await {
                Ok(()) => {
                    eprintln!("Subscribed {model:?} to 0x{group:04x}");
                    report.subscribed.push((model, group));
                }
                Err(error) => report
                    .problems
                    .push(format!("Subscribe {model:?} to 0x{group:04x}: {error}")),
            }
        }
    }
    Ok(())
}

/// Provisions, persists and configures a new fixture.
pub async fn provision(
    adapter: Arc<dyn BleAdapter>,
    directory: &Path,
    options: ProvisionOptions,
) -> Result<ProvisionReport> {
    let mut config = load_mesh_config(directory)?;
    if config.light(&options.key).is_some() {
        return Err(BleError::msg(format!(
            "Fixture key {} already exists",
            options.key
        )));
    }
    let template = config
        .light(&options.template)
        .cloned()
        .ok_or_else(|| BleError::msg(format!("Unknown template fixture {}", options.template)))?;
    let net_key = decode_hex_key(&config.net_key).ok_or_else(|| BleError::msg("Invalid NetKey"))?;
    let app_key = decode_hex_key(&config.app_key).ok_or_else(|| BleError::msg("Invalid AppKey"))?;

    let (transport, shared, sequences) =
        open_transport(directory, &config, adapter.clone(), options.debug)?;
    eprintln!(
        "Reading IV index and template {} from the mesh",
        template.name
    );
    connect(&transport, 3).await?;
    let iv_index = transport
        .iv_index()
        .ok_or_else(|| BleError::msg("No authenticated network beacon"))?;
    let plan = read_template(&transport, &template).await?;
    transport.disconnect().await;
    eprintln!(
        "IV index {iv_index}; template has {} models",
        plan.models.len()
    );

    let template_elements = plan
        .composition
        .models
        .iter()
        .map(|m| m.element + 1)
        .max()
        .unwrap_or(1);
    if template_elements > FIXTURE_ADDRESSES {
        return Err(BleError::msg(format!(
            "Template {} has {template_elements} elements; mesh.json supports at most \
             {FIXTURE_ADDRESSES} per fixture",
            plan.key
        )));
    }
    let elements = FIXTURE_ADDRESSES;
    let address = match options.address {
        Some(address) => {
            if let Some(taken) = reserved_in(&config, &options.reserved, address, elements) {
                return Err(BleError::msg(format!(
                    "Address {taken} in {address}..{} is a sender's source address",
                    u32::from(address) + u32::from(elements)
                )));
            }
            address
        }
        None => next_address(&config, elements, &options.reserved)?,
    };
    let entry = |device_key: &str| MeshLight {
        key: options.key.clone(),
        name: options.name.clone(),
        mac: options.mac.clone(),
        address,
        model: options.model,
        device_key: Some(device_key.to_owned()),
    };
    // Reject a bad key, name or address before the light joins the mesh.
    {
        let mut candidate = config.clone();
        candidate.lights.push(entry(&"0".repeat(32)));
        candidate.validate()?;
    }
    let (id, uuid) = find_device(adapter.as_ref(), &options.uuid).await?;
    eprintln!("Provisioning {uuid} as address {address}");
    let original = config.clone();
    let mesh_file = directory.join(MESH_FILE);
    let mut persist = |device_key: [u8; 16]| -> Result<()> {
        let mut next = original.clone();
        next.lights.push(entry(&hex(&device_key)));
        next.validate()?;
        atomic_json(&mesh_file, &next)?;
        Ok(())
    };
    let provisioned = run_provisioning(
        adapter.as_ref(),
        &id,
        &net_key,
        iv_index,
        address,
        elements,
        options.debug,
        &mut persist,
    )
    .await;
    let (capabilities, device_key) = match provisioned {
        Ok(result) => result,
        Err((Stage::BeforeData, error)) => {
            // Nothing committed the light; a saved key (if any) is withdrawn.
            atomic_json(&mesh_file, &original)?;
            return Err(error);
        }
        Err((Stage::Rejected, error)) => {
            atomic_json(&mesh_file, &original)?;
            return Err(error);
        }
        Err((Stage::DataSent, error)) => {
            return Err(BleError::msg(format!(
                "{error}. The light may already have joined the mesh as address {address}; \
                 its Device Key is saved in {} as fixture {}. If it still advertises as \
                 unprovisioned, remove that entry and try again.",
                mesh_file.display(),
                options.key
            )));
        }
    };
    if u16::from(capabilities.elements) != template_elements {
        eprintln!(
            "Device has {} element(s); template has {template_elements}",
            capabilities.elements
        );
    }

    let light = entry(&hex(&device_key));
    config.lights.push(light.clone());
    *shared.write().unwrap() = config.clone();
    eprintln!("Provisioned; Device Key saved to {}", mesh_file.display());

    let mut report = ProvisionReport {
        // The Device Key stays in mesh.json, out of printed output and logs.
        light: MeshLight {
            device_key: None,
            ..light
        },
        capabilities,
        iv_index,
        composition: None,
        bound: Vec::new(),
        subscribed: Vec::new(),
        product: None,
        problems: Vec::new(),
        mesh_file,
    };
    // The node restarts as a proxy after provisioning.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let configured = async {
        connect(&transport, 5).await?;
        configure(
            &transport,
            &plan,
            address,
            options.groups.as_deref(),
            &app_key,
            &mut report,
        )
        .await?;
        match transport.read_product_info(address).await {
            Ok(product) => report.product = Some(product),
            Err(error) => report.problems.push(format!("Product info: {error}")),
        }
        Ok::<(), BleError>(())
    }
    .await;
    transport.disconnect().await;
    let _ = sequences.lock().unwrap().close();
    if let Err(error) = configured {
        report.problems.push(format!("Configuration: {error}"));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{Advertisement, PeripheralState, ProxyCharacteristics};
    use amaran_mesh::crypto::{Mic, cmac, decrypt};
    use amaran_mesh::provision::{confirmation, k1, session_keys};
    use async_trait::async_trait;
    use p256::PublicKey;
    use p256::ecdh::EphemeralSecret;
    use p256::elliptic_curve::sec1::ToEncodedPoint;
    use rand_core::OsRng;

    /// What the simulated light does once it receives Provisioning Data.
    #[derive(Clone, Copy)]
    enum Ending {
        Complete,
        Refuse,
        DropLink,
    }

    #[derive(Default)]
    struct DeviceState {
        assembler: Option<ProxyAssembler>,
        inputs: Vec<u8>,
        secret: Option<EphemeralSecret>,
        ecdh: Option<[u8; 32]>,
        salt: Option<[u8; 16]>,
        provisioner_confirmation: Option<[u8; 16]>,
        device_key: Option<[u8; 16]>,
        data: Option<Vec<u8>>,
        saved_before_data: Option<bool>,
    }

    /// A PB-GATT light built from the same mesh primitives as the provisioner.
    struct FakeLight {
        ending: Ending,
        elements: u8,
        saved: Arc<Mutex<bool>>,
        random: [u8; 16],
        state: Mutex<DeviceState>,
        tx: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    }

    impl FakeLight {
        fn new(ending: Ending, saved: Arc<Mutex<bool>>) -> Self {
            Self {
                ending,
                elements: 1,
                saved,
                random: [7; 16],
                state: Mutex::new(DeviceState {
                    assembler: Some(ProxyAssembler::new()),
                    secret: Some(EphemeralSecret::random(&mut OsRng)),
                    ..DeviceState::default()
                }),
                tx: Mutex::new(None),
            }
        }

        fn reply(&self, pdu: &[u8]) {
            if let Some(tx) = self.tx.lock().unwrap().as_ref() {
                for fragment in proxy_fragments(3, pdu, DEFAULT_FRAGMENT_SIZE) {
                    let _ = tx.send(fragment);
                }
            }
        }

        fn handle(&self, pdu: &[u8]) {
            let mut st = self.state.lock().unwrap();
            match pdu[0] {
                0x00 => {
                    st.inputs.push(pdu[1]);
                    let capabilities = [self.elements, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
                    st.inputs.extend_from_slice(&capabilities);
                    drop(st);
                    let mut out = vec![0x01];
                    out.extend_from_slice(&capabilities);
                    self.reply(&out);
                }
                0x02 => st.inputs.extend_from_slice(&pdu[1..]),
                0x03 => {
                    let secret = st.secret.take().unwrap();
                    let point = secret.public_key().to_encoded_point(false);
                    let ours = point.as_bytes()[1..].to_vec();
                    let mut sec1 = [4u8; 65];
                    sec1[1..].copy_from_slice(&pdu[1..]);
                    let shared = secret.diffie_hellman(&PublicKey::from_sec1_bytes(&sec1).unwrap());
                    let mut ecdh = [0u8; 32];
                    ecdh.copy_from_slice(shared.raw_secret_bytes());
                    st.inputs.extend_from_slice(&pdu[1..]);
                    st.inputs.extend_from_slice(&ours);
                    st.salt = Some(cmac(&[0; 16], &st.inputs));
                    st.ecdh = Some(ecdh);
                    drop(st);
                    let mut out = vec![0x03];
                    out.extend_from_slice(&ours);
                    self.reply(&out);
                }
                0x05 => {
                    let mut value = [0u8; 16];
                    value.copy_from_slice(&pdu[1..]);
                    st.provisioner_confirmation = Some(value);
                    let key = k1(&st.ecdh.unwrap(), &st.salt.unwrap(), b"prck");
                    drop(st);
                    let mut out = vec![0x05];
                    out.extend_from_slice(&confirmation(&key, &self.random));
                    self.reply(&out);
                }
                0x06 => {
                    let mut provisioner_random = [0u8; 16];
                    provisioner_random.copy_from_slice(&pdu[1..]);
                    let (ecdh, salt) = (st.ecdh.unwrap(), st.salt.unwrap());
                    let key = k1(&ecdh, &salt, b"prck");
                    assert_eq!(
                        Some(confirmation(&key, &provisioner_random)),
                        st.provisioner_confirmation
                    );
                    let keys = session_keys(&ecdh, &salt, &provisioner_random, &self.random);
                    st.device_key = Some(keys.device_key);
                    st.data = Some(keys.session_key.to_vec());
                    st.inputs = keys.session_nonce.to_vec();
                    drop(st);
                    let mut out = vec![0x06];
                    out.extend_from_slice(&self.random);
                    self.reply(&out);
                }
                0x07 => {
                    st.saved_before_data = Some(*self.saved.lock().unwrap());
                    let mut key = [0u8; 16];
                    key.copy_from_slice(st.data.as_ref().unwrap());
                    let mut nonce = [0u8; 13];
                    nonce.copy_from_slice(&st.inputs);
                    let plain = decrypt(&key, &nonce, &pdu[1..], Mic::Large).unwrap();
                    assert_eq!(&plain[23..25], &12u16.to_be_bytes());
                    drop(st);
                    match self.ending {
                        Ending::Complete => self.reply(&[0x08]),
                        Ending::Refuse => self.reply(&[0x09, 0x06]),
                        Ending::DropLink => {
                            self.tx.lock().unwrap().take();
                        }
                    }
                }
                other => panic!("unexpected provisioning PDU {other:#04x}"),
            }
        }
    }

    #[async_trait]
    impl BlePeripheral for FakeLight {
        fn id(&self) -> String {
            "light".into()
        }
        fn state(&self) -> PeripheralState {
            PeripheralState::Connected
        }
        async fn connect(&self) -> Result<()> {
            Ok(())
        }
        fn cancel_connect(&self) {}
        async fn discover_proxy(&self) -> Result<ProxyCharacteristics> {
            Err(BleError::msg("not a proxy"))
        }
        async fn discover_provisioning(&self) -> Result<ProxyCharacteristics> {
            Ok(ProxyCharacteristics {
                supports_write_with_response: false,
            })
        }
        async fn subscribe(&self) -> Result<mpsc::UnboundedReceiver<Vec<u8>>> {
            let (tx, rx) = mpsc::unbounded_channel();
            *self.tx.lock().unwrap() = Some(tx);
            Ok(rx)
        }
        async fn write(&self, data: &[u8], _without_response: bool) -> Result<()> {
            let pdu = {
                let mut st = self.state.lock().unwrap();
                st.assembler.as_mut().unwrap().push(data)?
            };
            if let Some(pdu) = pdu {
                assert_eq!(pdu.kind, 3);
                self.handle(&pdu.data);
            }
            Ok(())
        }
        async fn disconnect(&self) -> Result<()> {
            Ok(())
        }
        async fn disconnected(&self) {
            std::future::pending::<()>().await;
        }
    }

    struct FakeAdapter {
        light: Arc<FakeLight>,
        uuids: Vec<&'static str>,
    }

    #[async_trait]
    impl BleAdapter for FakeAdapter {
        async fn wait_powered_on(&self) -> Result<()> {
            Ok(())
        }
        async fn powered_on(&self) -> bool {
            true
        }
        async fn start_scan(
            &self,
            _service: u16,
        ) -> Result<mpsc::UnboundedReceiver<Advertisement>> {
            let (tx, rx) = mpsc::unbounded_channel();
            for (index, uuid) in self.uuids.iter().enumerate() {
                let mut data: Vec<u8> = (0..16)
                    .map(|i| u8::from_str_radix(&uuid[i * 2..i * 2 + 2], 16).unwrap())
                    .collect();
                data.extend_from_slice(&[0, 0]);
                let _ = tx.send(Advertisement {
                    id: format!("light-{index}"),
                    rssi: Some(-50),
                    local_name: None,
                    service_data: vec![(MESH_PROVISIONING_SERVICE, data)],
                });
            }
            // Keep the channel open for the whole scan window, like a radio.
            std::mem::forget(tx);
            Ok(rx)
        }
        async fn stop_scan(&self) -> Result<()> {
            Ok(())
        }
        async fn peripheral(&self, _id: &str) -> Result<Arc<dyn BlePeripheral>> {
            Ok(self.light.clone())
        }
    }

    const RAY: &str = "34303136352d35414635374130306670";
    const OTHER: &str = "34303136352d35414635374130306671";

    async fn exchange(
        ending: Ending,
    ) -> (std::result::Result<[u8; 16], Stage>, Arc<FakeLight>, bool) {
        let saved = Arc::new(Mutex::new(false));
        let light = Arc::new(FakeLight::new(ending, saved.clone()));
        let adapter = FakeAdapter {
            light: light.clone(),
            uuids: vec![RAY],
        };
        let mut persisted = None;
        let mut persist = |key: [u8; 16]| -> Result<()> {
            persisted = Some(key);
            *saved.lock().unwrap() = true;
            Ok(())
        };
        let result = run_provisioning(
            &adapter,
            "light-0",
            &[0x11; 16],
            0,
            12,
            1,
            false,
            &mut persist,
        )
        .await
        .map(|(_, key)| key)
        .map_err(|(stage, _)| stage);
        assert_eq!(
            result.as_ref().ok(),
            persisted.as_ref().filter(|_| result.is_ok())
        );
        let saved_before_data = light.state.lock().unwrap().saved_before_data.unwrap();
        (result, light, saved_before_data)
    }

    #[tokio::test]
    async fn saves_the_device_key_before_sending_provisioning_data() {
        let (result, light, saved_before_data) = exchange(Ending::Complete).await;
        assert!(
            saved_before_data,
            "Device Key must be saved before Data is sent"
        );
        assert_eq!(
            result.unwrap(),
            light.state.lock().unwrap().device_key.unwrap()
        );
    }

    #[tokio::test]
    async fn reports_an_explicit_refusal_separately_from_a_lost_link() {
        assert_eq!(
            exchange(Ending::Refuse).await.0.unwrap_err(),
            Stage::Rejected
        );
        let (result, _, saved_before_data) = exchange(Ending::DropLink).await;
        assert!(saved_before_data);
        assert_eq!(result.unwrap_err(), Stage::DataSent);
    }

    #[tokio::test(start_paused = true)]
    async fn rejects_an_ambiguous_uuid_prefix() {
        let light = Arc::new(FakeLight::new(Ending::Complete, Arc::default()));
        let adapter = FakeAdapter {
            light,
            uuids: vec![RAY, OTHER],
        };
        let error = find_device(&adapter, "34303136352d3541").await.unwrap_err();
        assert!(error.to_string().contains("matches several"), "{error}");
        assert_eq!(find_device(&adapter, RAY).await.unwrap().1, RAY);
    }

    #[test]
    fn explicit_groups_reach_the_native_model_of_a_template_without_groups() {
        let model = |model: u16| MeshModel {
            element: 0,
            model,
            company: None,
        };
        let plan = TemplatePlan {
            key: "desk".into(),
            address: 6,
            composition: Composition {
                company: 0x211,
                product: 0,
                version: 0,
                features: 0,
                models: vec![model(2), model(NATIVE_GROUP_MODEL)],
            },
            models: vec![
                ModelPlan {
                    model: model(2),
                    bound: true,
                    subscribable: false,
                    groups: vec![],
                },
                ModelPlan {
                    model: model(NATIVE_GROUP_MODEL),
                    bound: true,
                    subscribable: true,
                    groups: vec![],
                },
            ],
        };
        assert_eq!(group_targets(&plan), vec![model(NATIVE_GROUP_MODEL)]);

        // Another model's memberships do not crowd out the native group model.
        let mut mixed = plan;
        mixed.models[0].subscribable = true;
        mixed.models[0].groups = vec![0xc000];
        assert_eq!(
            group_targets(&mixed),
            vec![model(2), model(NATIVE_GROUP_MODEL)]
        );
    }

    #[tokio::test]
    async fn refuses_a_light_with_more_elements_than_its_address_range() {
        let saved = Arc::new(Mutex::new(false));
        let mut light = FakeLight::new(Ending::Complete, saved.clone());
        light.elements = 3;
        let light = Arc::new(light);
        let adapter = FakeAdapter {
            light: light.clone(),
            uuids: vec![RAY],
        };
        let mut persist = |_: [u8; 16]| -> Result<()> {
            *saved.lock().unwrap() = true;
            Ok(())
        };
        let (stage, error) = run_provisioning(
            &adapter,
            "light-0",
            &[0x11; 16],
            0,
            8,
            FIXTURE_ADDRESSES,
            false,
            &mut persist,
        )
        .await
        .unwrap_err();
        assert!(matches!(stage, Stage::BeforeData), "{error}");
        assert!(error.to_string().contains("3 elements"), "{error}");
        assert!(!*saved.lock().unwrap());
        assert!(light.state.lock().unwrap().data.is_none());
    }

    #[test]
    fn allocation_skips_the_source_and_reserved_addresses() {
        let mut config: MeshConfig = serde_json::from_value(serde_json::json!({
            "netKey": "00".repeat(16), "appKey": "11".repeat(16),
            "source": 100, "lights": [
                { "key": "a", "name": "a", "mac": "", "address": 10, "model": "200x" }
            ]
        }))
        .unwrap();
        assert_eq!(next_address(&config, 2, &[]).unwrap(), 12);
        // The daemon (source 12) runs elsewhere: never hand out its address.
        assert_eq!(next_address(&config, 2, &[12]).unwrap(), 13);
        assert_eq!(next_address(&config, 2, &[13]).unwrap(), 14);
        config.source = 12;
        assert_eq!(next_address(&config, 2, &[14]).unwrap(), 15);
        assert_eq!(reserved_in(&config, &[20], 19, 2), Some(20));
        assert_eq!(reserved_in(&config, &[20], 21, 2), None);
    }

    struct CountingOfflineAdapter {
        scans: Arc<std::sync::atomic::AtomicU32>,
    }

    #[async_trait]
    impl BleAdapter for CountingOfflineAdapter {
        async fn wait_powered_on(&self) -> Result<()> {
            Ok(())
        }
        async fn powered_on(&self) -> bool {
            true
        }
        async fn start_scan(
            &self,
            _service: u16,
        ) -> Result<mpsc::UnboundedReceiver<Advertisement>> {
            self.scans.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (_tx, rx) = mpsc::unbounded_channel();
            Ok(rx)
        }
        async fn stop_scan(&self) -> Result<()> {
            Ok(())
        }
        async fn clear_scan_cache(&self) {}
        async fn peripheral(&self, id: &str) -> Result<Arc<dyn BlePeripheral>> {
            Err(BleError::msg(format!("unknown {id}")))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn connect_honors_transport_backoff_and_executes_every_attempt_without_trailing_sleep() {
        use std::sync::atomic::{AtomicU32, Ordering};

        // Prime now_ms() anchor before paused clock advances.
        let _ = crate::clock::now_ms();
        tokio::time::advance(Duration::from_secs(1)).await;

        let dir = tempfile::tempdir().unwrap();
        let config: MeshConfig = serde_json::from_value(serde_json::json!({
            "netKey": "00".repeat(16),
            "appKey": "11".repeat(16),
            "source": 100,
            "lights": [
                { "key": "a", "name": "a", "mac": "", "address": 10, "model": "200x" }
            ]
        }))
        .unwrap();
        let crypto = MeshCrypto::new(&config.net_key, &config.app_key).unwrap();
        let seq_file = dir.path().join(amaran_mesh::storage::SEQUENCE_FILE);
        std::fs::write(
            &seq_file,
            serde_json::json!({
                "networkId": hex(crypto.network_id()),
                "source": config.source,
                "next": 0
            })
            .to_string(),
        )
        .unwrap();

        let scans = Arc::new(AtomicU32::new(0));
        let adapter: Arc<dyn BleAdapter> = Arc::new(CountingOfflineAdapter {
            scans: scans.clone(),
        });
        let (transport, _, sequences) =
            open_transport(dir.path(), &config, adapter, false).unwrap();

        let start = tokio::time::Instant::now();
        let err = connect(&transport, 3).await.unwrap_err();
        let elapsed = start.elapsed();
        // All 3 attempts must have executed real BLE scans (before fix, attempts 2 & 3 hit 5s backoff -> only 1 scan).
        assert_eq!(scans.load(Ordering::SeqCst), 3, "err={err}");
        // Must NOT have wasted an extra sleep after the 3rd (final) failed attempt:
        // 3 scans (~15s) + 5s backoff + 10s backoff (~30s), well under 30s + 20s trailing backoff.
        assert!(
            elapsed < Duration::from_secs(36),
            "unexpected trailing sleep after final attempt: {elapsed:?}"
        );
        let _ = sequences.lock().unwrap().close();

        // Also verify attempts = 5 executes 5 real scans.
        let scans5 = Arc::new(AtomicU32::new(0));
        let adapter5: Arc<dyn BleAdapter> = Arc::new(CountingOfflineAdapter {
            scans: scans5.clone(),
        });
        let (transport5, _, sequences5) =
            open_transport(dir.path(), &config, adapter5, false).unwrap();
        let _ = connect(&transport5, 5).await.unwrap_err();
        assert_eq!(scans5.load(Ordering::SeqCst), 5);
        let _ = sequences5.lock().unwrap().close();
    }
}
