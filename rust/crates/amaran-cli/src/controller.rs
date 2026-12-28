//! The `LightController` interface of `src/deviceControl/types.ts`: one type over the BLE HTTP
//! backend (`BleHttp`) and the Amaran Desktop WebSocket backend (`Desktop`).
//!
//! Methods shared by both backends dispatch on the variant. BLE-only operations go through
//! [`Controller::ble`], which fails like `requireBleController` on the Desktop backend.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::ble_http::{
    AutomaticBatchEntry, AutomaticBatchTarget, BleHttp, CmdResult, Data, Device,
};
use crate::desktop::{AllCallback, AllLights, Desktop, REQUIRES_BLE};

pub enum Controller {
    Ble(BleHttp),
    Desktop(Desktop),
}

macro_rules! delegate {
    ($( $name:ident ( $($arg:ident : $ty:ty),* ); )*) => {
        $(
            pub async fn $name(&self, $($arg: $ty),*) -> CmdResult {
                match self {
                    Self::Ble(c) => c.$name($($arg),*).await,
                    Self::Desktop(c) => c.$name($($arg),*).await,
                }
            }
        )*
    };
}

impl Controller {
    pub fn devices(&self) -> &[Device] {
        match self {
            Self::Ble(c) => c.devices(),
            Self::Desktop(c) => c.devices(),
        }
    }

    /// `requireBleController`.
    pub fn ble(&self) -> anyhow::Result<&BleHttp> {
        match self {
            Self::Ble(c) => Ok(c),
            Self::Desktop(_) => anyhow::bail!(REQUIRES_BLE),
        }
    }

    pub fn desktop(&self) -> Option<&Desktop> {
        match self {
            Self::Ble(_) => None,
            Self::Desktop(c) => Some(c),
        }
    }

    pub fn is_ble(&self) -> bool {
        matches!(self, Self::Ble(_))
    }

    pub async fn get_device_capabilities(&self, node_id: &str) -> CmdResult {
        match self {
            Self::Ble(c) => c.get_device_capabilities(node_id),
            Self::Desktop(c) => c.get_node_config(node_id).await,
        }
    }

    pub async fn get_bulk_node_configs(
        &self,
        devices: &[Device],
    ) -> Result<Option<HashMap<String, Map<String, Value>>>, String> {
        match self {
            Self::Ble(c) => c.get_bulk_node_configs(devices).await,
            Self::Desktop(_) => Ok(None),
        }
    }

    delegate! {
        get_node_config(node_id: &str);
        turn_light_on(node_id: &str);
        turn_light_off(node_id: &str);
        toggle_light(node_id: &str);
        set_intensity(node_id: &str, intensity: f64);
        increment_intensity(node_id: &str, delta: f64);
        set_cct(node_id: &str, cct: f64, intensity: Option<f64>);
        increment_cct(node_id: &str, delta: f64, intensity: Option<f64>);
        set_hsi(node_id: &str, hue: f64, sat: f64, intensity: f64);
        set_color(node_id: &str, color: &str, intensity: Option<f64>);
        get_scene_list();
        save_scene(name: &str);
        delete_scene(id: &str);
        recall_scene(id: &str);
        update_scene(id: &str, name: Option<&str>);
        get_preset_list();
        recall_preset(node_id: &str, preset_id: &str);
        get_quickshot_list();
        set_quickshot(id: &str);
        get_group_list();
        create_group(name: &str);
        delete_group(id: &str);
        add_to_group(group_id: &str, node_id: &str);
        remove_from_group(group_id: &str, node_id: &str);
        get_system_effect_list();
        set_system_effect(node_id: &str, name: &str, intensity: Option<f64>);
        set_system_effect_for_all_lights(name: &str, intensity: Option<f64>);
        set_effect(node_id: &str, name: &str, args: &Map<String, Value>);
        set_effect_speed(node_id: &str, speed: f64);
        set_effect_intensity(node_id: &str, intensity: f64);
    }

    /// `getLightSleepStatus` (the BLE backend reads the whole fixture state).
    pub async fn get_light_sleep_status(&self, node_id: &str) -> CmdResult {
        match self {
            Self::Ble(c) => c.get_state(node_id).await,
            Self::Desktop(c) => c.get_light_sleep_status(node_id).await,
        }
    }

    /// `getIntensity`.
    pub async fn get_intensity(&self, node_id: &str) -> CmdResult {
        match self {
            Self::Ble(c) => c.get_state(node_id).await,
            Self::Desktop(c) => c.get_intensity(node_id).await,
        }
    }

    /// `getCCT`.
    pub async fn get_cct(&self, node_id: &str) -> CmdResult {
        match self {
            Self::Ble(c) => c.get_state(node_id).await,
            Self::Desktop(c) => c.get_cct(node_id).await,
        }
    }

    /// `setAutomaticCCT` when the backend has it, else `setCCT`; returns message and data.
    pub async fn set_automatic_cct(
        &self,
        node_id: &str,
        cct: f64,
        intensity: f64,
    ) -> Result<(String, Data), String> {
        match self {
            Self::Ble(c) => c.set_automatic_cct(node_id, cct, intensity).await,
            Self::Desktop(c) => c.set_cct_with_message(node_id, cct, intensity).await,
        }
    }

    pub async fn apply_automatic_cct_batch(
        &self,
        targets: &[AutomaticBatchTarget],
    ) -> Result<Option<HashMap<String, AutomaticBatchEntry>>, String> {
        match self {
            Self::Ble(c) => c.apply_automatic_cct_batch(targets).await,
            Self::Desktop(_) => Ok(None),
        }
    }

    /// The `...ForAllLights` helpers with their per-light callback. The BLE backend answers
    /// once for the whole batch; Amaran Desktop answers per light.
    pub async fn for_all_lights(
        &self,
        op: AllLights,
        callback: impl Fn(CmdResult) + Send + Sync + 'static,
    ) {
        match self {
            Self::Ble(c) => {
                let result = match op {
                    AllLights::On => c.turn_on_all_lights().await,
                    AllLights::Off => c.turn_off_all_lights().await,
                    AllLights::Toggle => c.toggle_all_lights().await,
                    AllLights::Intensity(i) => c.set_intensity_for_all_lights(i).await,
                    AllLights::IncrementIntensity(d) => {
                        c.increment_intensity_for_all_lights(d).await
                    }
                    AllLights::Cct { cct, intensity } => {
                        c.set_cct_and_intensity_for_all_lights(cct, intensity).await
                    }
                    AllLights::IncrementCct { delta, intensity } => {
                        c.increment_cct_for_all_lights(delta, intensity).await
                    }
                    AllLights::Hsi {
                        hue,
                        sat,
                        intensity,
                    } => c.set_hsi_for_all_lights(hue, sat, intensity).await,
                    AllLights::Color { color, intensity } => {
                        c.set_color_for_all_lights(&color, intensity).await
                    }
                    AllLights::SystemEffect { name, intensity } => {
                        c.set_system_effect_for_all_lights(&name, intensity).await
                    }
                };
                callback(result);
            }
            Self::Desktop(c) => {
                let callback: AllCallback = Arc::new(callback);
                c.apply_to_all_lights(&op, callback).await;
            }
        }
    }
}
