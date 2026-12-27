//! Pure Bluetooth Mesh protocol layer for Aputure Amaran fixtures.
//!
//! This crate is a faithful port of the protocol code in the TypeScript
//! `src/ble/` directory: mesh cryptography and PDU layouts, the ten-byte
//! Telink fixture packets, effects, colors, configuration-model messages,
//! proxy segmentation, program/media validation and the `mesh.json` /
//! `sequence.json` storage formats. It performs no Bluetooth I/O.

pub mod capabilities;
pub mod colors;
pub mod configuration;
pub mod crypto;
pub mod effects;
pub mod error;
pub mod fan;
pub mod media;
pub mod packets;
pub mod product;
pub mod programs;
pub mod provision;
pub mod proxy;
pub mod storage;
pub mod telink;
pub mod transitions;
pub mod util;

pub use capabilities::{Capabilities, capabilities, validate_action};
pub use crypto::{MeshCrypto, NetworkMessage};
pub use error::{Error, Result};
pub use storage::{
    LightModel, MeshConfig, MeshLight, SequenceStore, atomic_json, atomic_write, load_mesh_config,
};
pub use telink::{FanMode, FanState, FixtureState, Mode};
