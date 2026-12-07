//! Provisions a new fixture into the existing mesh over PB-GATT and gives it
//! the same AppKey bindings and group subscriptions as a template fixture,
//! without Amaran Desktop.
//!
//! The Device Key is written to `mesh.json` as soon as provisioning completes,
//! before any configuration step, so a later failure never loses it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::mpsc;

use amaran_mesh::configuration::{Composition, MeshModel};
use amaran_mesh::product::{ProductInfo, provisioning_advertisement};
use amaran_mesh::provision::{
    Provisioner, ProvisioningCapabilities, accepts_app_key_status, accepts_model_app_status,
    app_key_add_request, model_app_bind_request, status_reason,
};
use amaran_mesh::proxy::{DEFAULT_FRAGMENT_SIZE, ProxyAssembler, proxy_fragments};
use amaran_mesh::storage::{MESH_FILE, atomic_json};
use amaran_mesh::util::decode_hex_key;
use amaran_mesh::{LightModel, MeshConfig, MeshCrypto, MeshLight, SequenceStore, load_mesh_config};

use crate::backend::{BleAdapter, BlePeripheral, MESH_PROVISIONING_SERVICE};
use crate::clock::deadline;
use crate::error::{BleError, Result};
use crate::link::{Accept, MeshLink};
use crate::native_groups::{change_subscription, model_bindings, read_composition, subscriptions};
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

async fn connect(transport: &MeshTransport, attempts: u32) -> Result<()> {
    let mut last = None;
    for attempt in 0..attempts {
        match transport.connect().await {
            Ok(()) => return Ok(()),
            Err(error) => {
                eprintln!("Mesh connect attempt {} failed: {error}", attempt + 1);
                last = Some(error);
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
    Err(last.unwrap_or_else(|| BleError::msg("Mesh connect failed")))
}

/// Reads a template fixture's bindings and subscriptions.
pub async fn read_template(link: &dyn MeshLink, light: &MeshLight) -> Result<TemplatePlan> {
    let composition = read_composition(link, light.address).await?;
    let mut models = Vec::new();
    for model in &composition.models {
        if configuration_model(model) {
            continue;
        }
        let bound = match model_bindings(link, light.address, *model).await {
            Ok(keys) => keys.contains(&0),
            Err(error) => {
                eprintln!("{}: bindings of {model:?} unreadable: {error}", light.name);
                false
            }
        };
        // Models without subscription support answer with an error status.
        let groups = subscriptions(link, light.address, *model)
            .await
            .unwrap_or_default();
        let relative = MeshModel {
            element: model.element - light.address,
            ..*model
        };
        models.push(ModelPlan {
            model: relative,
            bound,
            groups,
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

async fn find_device(adapter: &dyn BleAdapter, wanted: &str) -> Result<(String, String)> {
    let wanted = wanted.to_lowercase();
    let mut advertisements = deadline(
        adapter.start_scan(MESH_PROVISIONING_SERVICE),
        5000,
        "Provisioning scan start",
    )
    .await?;
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut found = None;
    while found.is_none() {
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
                    eprintln!(
                        "Found unprovisioned device {} ({} dBm)",
                        parsed.uuid,
                        advertisement.rssi.map_or_else(|| "?".into(), |r| r.to_string())
                    );
                    found = Some((advertisement.id.clone(), parsed.uuid));
                }
            }
        }
    }
    deadline(adapter.stop_scan(), 3000, "Provisioning scan stop").await?;
    found.ok_or_else(|| {
        BleError::msg(format!(
            "No unprovisioned device with UUID {wanted} is advertising nearby"
        ))
    })
}

/// Runs the PB-GATT exchange and returns the capabilities and Device Key.
async fn run_provisioning(
    adapter: &dyn BleAdapter,
    id: &str,
    net_key: &[u8; 16],
    iv_index: u32,
    address: u16,
    debug: bool,
) -> Result<(ProvisioningCapabilities, [u8; 16])> {
    let peripheral = adapter.peripheral(id).await?;
    deadline(peripheral.connect(), 15_000, "BLE connect").await?;
    let result = async {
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
        link.send(&provisioner.data(net_key, iv_index, false, address)?)
            .await?;
        let complete = link.receive("Provisioning Complete").await?;
        provisioner.on_complete(&complete)?;
        Ok((
            capabilities,
            provisioner.device_key().expect("derived device key"),
        ))
    }
    .await;
    let _ = deadline(peripheral.disconnect(), 5000, "BLE disconnect").await;
    result
}

fn next_address(config: &MeshConfig, elements: u16) -> Result<u16> {
    let mut candidate = config
        .lights
        .iter()
        .map(|light| light.address + 2)
        .max()
        .unwrap_or(2);
    while (candidate..candidate + elements).contains(&config.source) {
        candidate += 1;
    }
    if u32::from(candidate) + u32::from(elements) > 0x7fff {
        return Err(BleError::msg("No unicast address range is free"));
    }
    Ok(candidate)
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
            Some(groups) if !item.groups.is_empty() => groups.to_vec(),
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

    let (id, uuid) = find_device(adapter.as_ref(), &options.uuid).await?;
    let elements = plan
        .composition
        .models
        .iter()
        .map(|m| m.element + 1)
        .max()
        .unwrap_or(1);
    let address = match options.address {
        Some(address) => address,
        None => next_address(&config, elements)?,
    };
    eprintln!("Provisioning {uuid} as address {address}");
    let (capabilities, device_key) = run_provisioning(
        adapter.as_ref(),
        &id,
        &net_key,
        iv_index,
        address,
        options.debug,
    )
    .await?;
    if u16::from(capabilities.elements) != elements {
        eprintln!(
            "Device has {} element(s); template has {elements}",
            capabilities.elements
        );
    }

    let light = MeshLight {
        key: options.key.clone(),
        name: options.name.clone(),
        mac: options.mac.clone(),
        address,
        model: options.model,
        device_key: Some(hex(&device_key)),
    };
    config.lights.push(light.clone());
    config.validate()?;
    let mesh_file = directory.join(MESH_FILE);
    atomic_json(&mesh_file, &config)?;
    *shared.write().unwrap() = config.clone();
    eprintln!("Provisioned; Device Key saved to {}", mesh_file.display());

    let mut report = ProvisionReport {
        light,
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
