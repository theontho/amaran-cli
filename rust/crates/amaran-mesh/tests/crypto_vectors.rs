//! Crypto vectors generated from the TypeScript implementation.

mod common;

use amaran_mesh::crypto::{self, Mic, NetworkMessage};
use amaran_mesh::{Error, MeshCrypto};
use common::*;
use serde_json::{Value, json};

fn key(text: &str) -> [u8; 16] {
    unhex(text).try_into().unwrap()
}

fn message(value: &Value) -> NetworkMessage {
    NetworkMessage {
        source: n(&value["source"]) as u16,
        destination: n(&value["destination"]) as u16,
        sequence: n(&value["sequence"]) as u32,
        iv: n(&value["iv"]) as u32,
        control: value["control"].as_bool().unwrap(),
        transport: unhex(s(&value["transport"])),
    }
}

fn message_json(message: NetworkMessage) -> Value {
    json!({
        "source": message.source,
        "destination": message.destination,
        "sequence": message.sequence,
        "iv": message.iv,
        "control": message.control,
        "transport": hex(&message.transport),
    })
}

#[test]
fn aes_cmac_ccm_and_nonce_match_typescript() {
    let vectors = fixture("crypto.json");
    for v in vectors["aes"].as_array().unwrap() {
        let data: [u8; 16] = unhex(s(&v["data"])).try_into().unwrap();
        assert_eq!(
            hex(&crypto::aes_block(&key(s(&v["key"])), &data)),
            s(&v["out"])
        );
    }
    for v in vectors["cmac"].as_array().unwrap() {
        let mac = crypto::cmac(&key(s(&v["key"])), &unhex(s(&v["message"])));
        assert_eq!(hex(&mac), s(&v["mac"]), "{v}");
    }
    for v in vectors["ccm"].as_array().unwrap() {
        let mic = if n(&v["mic"]) == 8.0 {
            Mic::Large
        } else {
            Mic::Small
        };
        let nonce: [u8; 13] = unhex(s(&v["nonce"])).try_into().unwrap();
        let k = key(s(&v["key"]));
        let cipher = crypto::encrypt(&k, &nonce, &unhex(s(&v["plain"])), mic);
        assert_eq!(hex(&cipher), s(&v["cipher"]), "{v}");
        assert_eq!(
            hex(&crypto::decrypt(&k, &nonce, &cipher, mic).unwrap()),
            s(&v["plain"])
        );
        let mut tampered = cipher.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(matches!(
            crypto::decrypt(&k, &nonce, &tampered, mic),
            Err(Error::Authentication)
        ));
    }
    for v in vectors["nonce"].as_array().unwrap() {
        let a: Vec<f64> = v["args"].as_array().unwrap().iter().map(n).collect();
        let out = crypto::nonce(
            a[0] as u8,
            a[1] as u8,
            a[2] as u32,
            a[3] as u16,
            a[4] as u16,
            a[5] as u32,
        );
        assert_eq!(hex(&out), s(&v["out"]));
    }
}

#[test]
fn nist_cmac_and_mesh_sample_keys() {
    let k = key("2b7e151628aed2a6abf7158809cf4f3c");
    assert_eq!(
        hex(&crypto::cmac(&k, &[])),
        "bb1d6929e95937287fa37d129b756746"
    );
    assert_eq!(
        hex(&crypto::cmac(
            &k,
            &unhex("6bc1bee22e409f96e93d7e117393172a")
        )),
        "070a16b46b4d4144f79bdd9dd04a287c"
    );
    let mesh = MeshCrypto::new(
        "7dd7364cd842ad18c17c2b820c84c3d6",
        "63964771734fbd76e3b40519d1d94a48",
    )
    .unwrap();
    assert_eq!(mesh.nid(), 0x68);
    assert_eq!(hex(mesh.network_id()), "3ecaff672f673370");
    assert_eq!(mesh.aid(), 0x26);
}

#[test]
fn mesh_keys_and_pdus_match_typescript() {
    let vectors = fixture("crypto.json");
    for v in vectors["badKeys"].as_array().unwrap() {
        let result = MeshCrypto::new(s(&v["key"]), &"0".repeat(32)).map(|_| true);
        check("bad key", result, &v["result"], |ok| json!(ok));
    }
    for set in vectors["mesh"].as_array().unwrap() {
        let mesh = MeshCrypto::new(s(&set["net"]), s(&set["app"])).unwrap();
        assert_eq!(f64::from(mesh.nid()), n(&set["nid"]));
        assert_eq!(f64::from(mesh.aid()), n(&set["aid"]));
        assert_eq!(hex(mesh.network_id()), s(&set["networkId"]));

        for v in set["networks"].as_array().unwrap() {
            let msg = message(&v["message"]);
            let proxy = v["proxy"].as_bool().unwrap();
            let pdu = mesh.network(&msg, proxy).unwrap();
            assert_eq!(hex(&pdu), s(&v["pdu"]), "{v}");
            check(
                "readSame",
                mesh.read_network(&pdu, msg.iv, proxy),
                &v["readSame"],
                message_json,
            );
            match msg.iv.checked_add(1) {
                Some(next) => check(
                    "readNext",
                    mesh.read_network(&pdu, next, proxy),
                    &v["readNext"],
                    message_json,
                ),
                None => assert!(v["readNext"].get("error").is_some()),
            }
            // Wrong IV or tampering must fail authentication.
            if let Some(wrong) = msg.iv.checked_add(2) {
                assert!(mesh.read_network(&pdu, wrong, proxy).is_err());
            }
            let mut tampered = pdu.clone();
            *tampered.last_mut().unwrap() ^= 1;
            assert!(mesh.read_network(&tampered, msg.iv, proxy).is_err());
            assert!(mesh.read_network(&pdu, msg.iv, !proxy).is_err());
        }

        for v in set["accesses"].as_array().unwrap() {
            let data = unhex(s(&v["data"]));
            let (seq, src, dst, iv) = (
                n(&v["sequence"]) as u32,
                n(&v["source"]) as u16,
                n(&v["destination"]) as u16,
                n(&v["iv"]) as u32,
            );
            let result = mesh.access(&data, seq, src, dst, iv);
            check(
                "access",
                result
                    .as_ref()
                    .map(|x| hex(x))
                    .map_err(|e| Error::Invalid(e.to_string())),
                &v["out"],
                |x| json!(x),
            );
            if let Ok(lower) = result {
                assert_eq!(lower[0], 0x40 | mesh.aid());
                let msg = NetworkMessage {
                    source: src,
                    destination: dst,
                    sequence: seq,
                    iv,
                    control: false,
                    transport: vec![],
                };
                assert_eq!(
                    mesh.read_access(&lower[1..], &msg, seq, false).unwrap(),
                    data
                );
                let wrong = NetworkMessage {
                    destination: dst.wrapping_add(1),
                    ..msg
                };
                assert!(mesh.read_access(&lower[1..], &wrong, seq, false).is_err());
            }
        }

        let device_key = s(&set["deviceKey"]);
        for v in set["deviceAccesses"].as_array().unwrap() {
            let data = unhex(s(&v["data"]));
            let (seq, src, dst, iv) = (
                n(&v["sequence"]) as u32,
                n(&v["source"]) as u16,
                n(&v["destination"]) as u16,
                n(&v["iv"]) as u32,
            );
            let result = mesh.device_access(device_key, &data, seq, src, dst, iv);
            check(
                "device access",
                result
                    .as_ref()
                    .map(|x| hex(x))
                    .map_err(|e| Error::Invalid(e.to_string())),
                &v["out"],
                |x| json!(x),
            );
            if let Ok(lower) = result {
                assert_eq!(lower[0], 0);
                let msg = NetworkMessage {
                    source: src,
                    destination: dst,
                    sequence: seq,
                    iv,
                    control: false,
                    transport: vec![],
                };
                assert_eq!(
                    mesh.read_device_access(device_key, &lower[1..], &msg, seq, false)
                        .unwrap(),
                    data
                );
                assert!(mesh.read_access(&lower[1..], &msg, seq, false).is_err());
            }
        }

        for v in set["largeMic"].as_array().unwrap() {
            let msg = NetworkMessage {
                source: n(&v["source"]) as u16,
                destination: n(&v["destination"]) as u16,
                sequence: 0,
                iv: n(&v["iv"]) as u32,
                control: false,
                transport: vec![],
            };
            let read = mesh
                .read_access(
                    &unhex(s(&v["cipher"])),
                    &msg,
                    n(&v["sequence"]) as u32,
                    true,
                )
                .unwrap();
            assert_eq!(hex(&read), s(&v["read"]));
            assert_eq!(hex(&read), s(&v["plain"]));
        }

        for v in set["beacons"].as_array().unwrap() {
            check(
                "beacon",
                mesh.read_beacon(&unhex(s(&v["data"]))),
                &v["result"],
                |iv| json!(iv),
            );
        }
        for v in set["adverts"].as_array().unwrap() {
            let addresses: Vec<u16> = v["addresses"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| n(a) as u16)
                .collect();
            assert_eq!(
                mesh.matches_advertisement(&unhex(s(&v["data"])), &addresses),
                v["matches"].as_bool().unwrap(),
                "{v}"
            );
        }
    }
}

const NET: &str = "7dd7364cd842ad18c17c2b820c84c3d6";
const APP: &str = "63964771734fbd76e3b40519d1d94a48";
const DEVICE: &str = "2b7e151628aed2a6abf7158809cf4f3c";

#[test]
fn authenticates_network_pdus_in_both_modes() {
    let mesh = MeshCrypto::new(NET, APP).unwrap();
    for proxy in [false, true] {
        let msg = NetworkMessage {
            source: 32766,
            destination: if proxy { 0 } else { 6 },
            sequence: 128,
            iv: 0,
            control: proxy,
            transport: vec![0, 0],
        };
        let mut encoded = mesh.network(&msg, proxy).unwrap();
        assert_eq!(mesh.read_network(&encoded, 0, proxy).unwrap(), msg);
        *encoded.last_mut().unwrap() ^= 1;
        assert!(mesh.read_network(&encoded, 0, proxy).is_err());
    }
}

#[test]
fn rejects_bad_network_pdus_and_iv() {
    let mesh = MeshCrypto::new(NET, APP).unwrap();
    let msg = NetworkMessage {
        source: 1,
        destination: 6,
        sequence: 1,
        iv: 1,
        control: false,
        transport: vec![1],
    };
    let pdu = mesh.network(&msg, false).unwrap();
    assert_eq!(
        mesh.read_network(&pdu, 0, false).unwrap_err().to_string(),
        "Unexpected mesh IV index"
    );
    assert_eq!(
        mesh.read_network(&pdu[..13], 1, false)
            .unwrap_err()
            .to_string(),
        "Invalid mesh network PDU"
    );
    let mut other = pdu.clone();
    other[0] ^= 1;
    assert_eq!(
        mesh.read_network(&other, 1, false).unwrap_err().to_string(),
        "Invalid mesh network PDU"
    );
    let too_big = NetworkMessage {
        sequence: 0x100_0000,
        ..msg
    };
    assert!(mesh.network(&too_big, false).is_err());
    assert!(mesh.access(&[0; 11], 0x100_0000, 1, 2, 0).is_err());
}

#[test]
fn application_data_is_bound_to_destination() {
    let mesh = MeshCrypto::new(NET, APP).unwrap();
    let msg = NetworkMessage {
        source: 6,
        destination: 1,
        sequence: 555,
        iv: 0,
        control: false,
        transport: vec![],
    };
    let mut access = vec![0x26];
    access.extend(amaran_mesh::telink::read_state_packet());
    let lower = mesh.access(&access, 555, 6, 1, 0).unwrap();
    assert_eq!(
        mesh.read_access(&lower[1..], &msg, 555, false).unwrap(),
        access
    );
    let wrong = NetworkMessage {
        destination: 32766,
        ..msg
    };
    assert!(mesh.read_access(&lower[1..], &wrong, 555, false).is_err());
    assert_eq!(
        mesh.access(&[0; 12], 1, 1, 1, 0).unwrap_err().to_string(),
        "Unsegmented mesh access payload exceeds 11 bytes"
    );
}

#[test]
fn selects_only_configured_network_advertisements() {
    let mesh = MeshCrypto::new(NET, APP).unwrap();
    let mut advert = vec![0];
    advert.extend(mesh.network_id());
    assert!(mesh.matches_advertisement(&advert, &[6]));
    assert!(!mesh.matches_advertisement(&[0; 9], &[6]));
    assert!(mesh.read_beacon(&[0; 22]).is_err());
}

#[test]
fn device_key_nonces_are_independent() {
    // Port of meshConfiguration.test.ts "uses Device nonces independently of application encryption".
    let mesh = MeshCrypto::new(NET, APP).unwrap();
    let data = unhex("800800");
    let lower = mesh.device_access(DEVICE, &data, 128, 32766, 6, 0).unwrap();
    let msg = NetworkMessage {
        source: 32766,
        destination: 6,
        sequence: 128,
        iv: 0,
        control: false,
        transport: lower.clone(),
    };
    assert_eq!(lower[0], 0);
    assert_eq!(
        mesh.read_device_access(DEVICE, &lower[1..], &msg, 128, false)
            .unwrap(),
        data
    );
    assert!(mesh.read_access(&lower[1..], &msg, 128, false).is_err());
    assert!(
        mesh.read_device_access(APP, &lower[1..], &msg, 128, false)
            .is_err()
    );
    let error = mesh
        .device_access(DEVICE, &[0; 12], 129, 32766, 6, 0)
        .unwrap_err();
    assert!(error.to_string().contains("segmented"));
    assert_eq!(
        mesh.device_access("xyz", &data, 1, 1, 1, 0)
            .unwrap_err()
            .to_string(),
        "Invalid Device Key"
    );
}
