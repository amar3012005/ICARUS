//! Known-answer tests against published vectors. Sources: `vectors/README.md`.
//!
//! Every loop counts its cases, so an empty or renamed vector file fails instead of passing.

use serde_json::Value;

fn load(name: &str) -> Value {
    let path = format!("{}/tests/vectors/{name}.json", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn bytes(v: &Value, field: &str) -> Vec<u8> {
    let s = v[field]
        .as_str()
        .unwrap_or_else(|| panic!("missing field {field} in {v}"));
    hex::decode(s).expect("hex")
}

/// Every test case of a file, with its group.
fn cases(file: &Value) -> impl Iterator<Item = (&Value, &Value)> {
    file["testGroups"]
        .as_array()
        .expect("testGroups")
        .iter()
        .flat_map(|g| {
            g["tests"]
                .as_array()
                .expect("tests")
                .iter()
                .map(move |t| (g, t))
        })
}

fn parameter_set(group: &Value) -> &str {
    group["parameterSet"].as_str().expect("parameterSet")
}

mod ml_dsa_fips204 {
    use super::*;
    use ml_dsa::{
        EncodedSignature, EncodedVerifyingKey, ExpandedSigningKey, ExpandedSigningKeyBytes,
        Keypair, MlDsa65, MlDsa87, MlDsaParams, Signature, SigningKey, VerifyingKey, B32,
    };

    fn keygen<P: MlDsaParams>(t: &Value) {
        let seed = B32::try_from(bytes(t, "seed").as_slice()).unwrap();
        let sk = SigningKey::<P>::from_seed(&seed);
        assert_eq!(
            sk.verifying_key().encode().as_slice(),
            bytes(t, "pk"),
            "tcId {}",
            t["tcId"]
        );
        #[allow(deprecated)]
        let expanded = sk.expanded_key().to_expanded();
        assert_eq!(expanded.as_slice(), bytes(t, "sk"), "tcId {}", t["tcId"]);
    }

    fn siggen<P: MlDsaParams>(group: &Value, t: &Value) {
        let enc = ExpandedSigningKeyBytes::<P>::try_from(bytes(t, "sk").as_slice()).unwrap();
        #[allow(deprecated)]
        let sk = ExpandedSigningKey::<P>::from_expanded(&enc);
        let (msg, ctx) = (bytes(t, "message"), bytes(t, "context"));
        let sig = if group["deterministic"].as_bool().unwrap() {
            sk.sign_deterministic(&msg, &ctx).unwrap()
        } else {
            // FIPS 204 algorithm 2: M' = 0 || |ctx| || ctx || M.
            let prefix = [0u8, u8::try_from(ctx.len()).unwrap()];
            let rnd = B32::try_from(bytes(t, "rnd").as_slice()).unwrap();
            sk.sign_internal(&[&prefix, &ctx, &msg], &rnd)
        };
        assert_eq!(
            sig.encode().as_slice(),
            bytes(t, "signature"),
            "tcId {}",
            t["tcId"]
        );
    }

    fn sigver<P: MlDsaParams>(t: &Value) {
        let vk = EncodedVerifyingKey::<P>::try_from(bytes(t, "pk").as_slice()).unwrap();
        let vk = VerifyingKey::<P>::decode(&vk);
        // A signature that cannot even be decoded counts as rejected.
        let accepted = EncodedSignature::<P>::try_from(bytes(t, "signature").as_slice())
            .ok()
            .and_then(|enc| Signature::<P>::decode(&enc))
            .is_some_and(|sig| {
                vk.verify_with_context(&bytes(t, "message"), &bytes(t, "context"), &sig)
            });
        assert_eq!(
            accepted,
            t["testPassed"].as_bool().unwrap(),
            "tcId {} ({})",
            t["tcId"],
            t["reason"]
        );
    }

    #[test]
    fn key_generation() {
        let mut n = 0;
        for (g, t) in cases(&load("ML-DSA-keyGen-FIPS204")) {
            match parameter_set(g) {
                "ML-DSA-65" => keygen::<MlDsa65>(t),
                "ML-DSA-87" => keygen::<MlDsa87>(t),
                other => panic!("unexpected {other}"),
            }
            n += 1;
        }
        assert_eq!(n, 10);
    }

    #[test]
    fn signature_generation() {
        let mut n = 0;
        for (g, t) in cases(&load("ML-DSA-sigGen-FIPS204")) {
            match parameter_set(g) {
                "ML-DSA-65" => siggen::<MlDsa65>(g, t),
                "ML-DSA-87" => siggen::<MlDsa87>(g, t),
                other => panic!("unexpected {other}"),
            }
            n += 1;
        }
        assert_eq!(n, 12);
    }

    #[test]
    fn signature_verification() {
        let file = load("ML-DSA-sigVer-FIPS204");
        let mut n = 0;
        for (g, t) in cases(&file) {
            match parameter_set(g) {
                "ML-DSA-65" => sigver::<MlDsa65>(t),
                "ML-DSA-87" => sigver::<MlDsa87>(t),
                other => panic!("unexpected {other}"),
            }
            n += 1;
        }
        assert!(n >= 8, "only {n} cases");
        assert!(cases(&file).any(|(_, t)| t["testPassed"] == true));
        assert!(cases(&file).any(|(_, t)| t["testPassed"] == false));
    }
}

mod ml_kem_fips203 {
    use super::*;
    use ml_kem::{
        kem::{Decapsulate, KeyExport},
        DecapsulationKey, EncapsulationKey, ExpandedDecapsulationKey, MlKem768, Seed, B32,
    };

    type Dk = DecapsulationKey<MlKem768>;
    type Ek = EncapsulationKey<MlKem768>;

    fn expanded(t: &Value) -> Option<Dk> {
        let enc = ExpandedDecapsulationKey::<MlKem768>::try_from(bytes(t, "dk").as_slice()).ok()?;
        #[allow(deprecated)]
        let dk = Dk::from_expanded(&enc).ok();
        dk
    }

    fn encapsulation_key(t: &Value) -> Option<Ek> {
        let enc = bytes(t, "ek");
        Ek::new(&enc.as_slice().try_into().ok()?).ok()
    }

    #[test]
    fn key_generation() {
        let mut n = 0;
        for (g, t) in cases(&load("ML-KEM-keyGen-FIPS203")) {
            assert_eq!(parameter_set(g), "ML-KEM-768");
            let mut seed = bytes(t, "d");
            seed.extend(bytes(t, "z"));
            let dk = Dk::from_seed(Seed::try_from(seed.as_slice()).unwrap());
            assert_eq!(dk.encapsulation_key().to_bytes().as_slice(), bytes(t, "ek"));
            assert!(expanded(t).expect("dk") == dk, "tcId {}", t["tcId"]);
            n += 1;
        }
        assert_eq!(n, 5);
    }

    #[test]
    fn encapsulation_decapsulation_and_key_checks() {
        let (mut enc, mut dec, mut checks) = (0, 0, 0);
        for (g, t) in cases(&load("ML-KEM-encapDecap-FIPS203")) {
            assert_eq!(parameter_set(g), "ML-KEM-768");
            match g["function"].as_str().unwrap() {
                "encapsulation" => {
                    let m = B32::try_from(bytes(t, "m").as_slice()).unwrap();
                    let ek = encapsulation_key(t).expect("ek");
                    let (c, k) = ek.encapsulate_deterministic(&m);
                    assert_eq!(c.as_slice(), bytes(t, "c"), "tcId {}", t["tcId"]);
                    assert_eq!(k.as_slice(), bytes(t, "k"), "tcId {}", t["tcId"]);
                    enc += 1;
                }
                "decapsulation" => {
                    // Includes modified ciphertexts: FIPS 203 implicit rejection gives a
                    // different, specified key rather than an error.
                    let dk = expanded(t).expect("dk");
                    let c = bytes(t, "c");
                    let k = dk.decapsulate(&c.as_slice().try_into().unwrap());
                    assert_eq!(k.as_slice(), bytes(t, "k"), "tcId {}", t["tcId"]);
                    dec += 1;
                }
                "decapsulationKeyCheck" => {
                    assert_eq!(
                        expanded(t).is_some(),
                        t["testPassed"].as_bool().unwrap(),
                        "tcId {} ({})",
                        t["tcId"],
                        t["reason"]
                    );
                    checks += 1;
                }
                "encapsulationKeyCheck" => {
                    assert_eq!(
                        encapsulation_key(t).is_some(),
                        t["testPassed"].as_bool().unwrap(),
                        "tcId {} ({})",
                        t["tcId"],
                        t["reason"]
                    );
                    checks += 1;
                }
                other => panic!("unexpected {other}"),
            }
        }
        assert!(enc >= 5 && dec >= 5 && checks >= 10, "{enc} {dec} {checks}");
    }
}

mod slh_dsa_fips205 {
    use super::*;
    use slh_dsa::{ParameterSet, Sha2_128s, Sha2_256s, Signature, SigningKey, VerifyingKey};

    // 256s: root and checkpoint keys. 128s: checkpoints written by ICARUS 0.1.x.

    fn keygen<P: ParameterSet>(t: &Value) {
        let sk = SigningKey::<P>::slh_keygen_internal(
            &bytes(t, "skSeed"),
            &bytes(t, "skPrf"),
            &bytes(t, "pkSeed"),
        );
        assert_eq!(sk.to_bytes().as_slice(), bytes(t, "sk"));
        assert_eq!(sk.as_ref().to_bytes().as_slice(), bytes(t, "pk"));
    }

    fn siggen<P: ParameterSet>(group: &Value, t: &Value) {
        let sk = SigningKey::<P>::try_from(bytes(t, "sk").as_slice()).unwrap();
        let rnd =
            (!group["deterministic"].as_bool().unwrap()).then(|| bytes(t, "additionalRandomness"));
        let sig = sk
            .try_sign_with_context(&bytes(t, "message"), &bytes(t, "context"), rnd.as_deref())
            .unwrap();
        assert!(
            sig.to_bytes().as_slice() == bytes(t, "signature"),
            "tcId {}",
            t["tcId"]
        );
    }

    fn sigver<P: ParameterSet>(t: &Value) {
        let vk = VerifyingKey::<P>::try_from(bytes(t, "pk").as_slice()).unwrap();
        let accepted =
            Signature::<P>::try_from(bytes(t, "signature").as_slice()).is_ok_and(|sig| {
                vk.try_verify_with_context(&bytes(t, "message"), &bytes(t, "context"), &sig)
                    .is_ok()
            });
        assert_eq!(
            accepted,
            t["testPassed"].as_bool().unwrap(),
            "tcId {} ({})",
            t["tcId"],
            t["reason"]
        );
    }

    type Case = fn(&Value, &Value);

    /// Run every case of a file and return how many there were per parameter set.
    fn each(name: &str, run_128: Case, run_256: Case) -> (u32, u32) {
        let (mut small, mut large) = (0, 0);
        for (g, t) in cases(&load(name)) {
            match parameter_set(g) {
                "SLH-DSA-SHA2-128s" => {
                    run_128(g, t);
                    small += 1;
                }
                "SLH-DSA-SHA2-256s" => {
                    run_256(g, t);
                    large += 1;
                }
                other => panic!("unexpected {other}"),
            }
        }
        (small, large)
    }

    #[test]
    fn key_generation() {
        let n = each(
            "SLH-DSA-keyGen-FIPS205",
            |_, t| keygen::<Sha2_128s>(t),
            |_, t| keygen::<Sha2_256s>(t),
        );
        assert_eq!(n, (5, 5));
    }

    #[test]
    fn signature_generation() {
        let n = each(
            "SLH-DSA-sigGen-FIPS205",
            siggen::<Sha2_128s>,
            siggen::<Sha2_256s>,
        );
        assert_eq!(n, (4, 4));
    }

    #[test]
    fn signature_verification() {
        let n = each(
            "SLH-DSA-sigVer-FIPS205",
            |_, t| sigver::<Sha2_128s>(t),
            |_, t| sigver::<Sha2_256s>(t),
        );
        assert!(n.0 >= 3 && n.1 >= 3, "{n:?}");
        let file = load("SLH-DSA-sigVer-FIPS205");
        for set in ["SLH-DSA-SHA2-128s", "SLH-DSA-SHA2-256s"] {
            for passed in [true, false] {
                assert!(
                    cases(&file).any(|(g, t)| parameter_set(g) == set && t["testPassed"] == passed)
                );
            }
        }
    }
}

mod argon2id_rfc9106 {
    use argon2::{Algorithm, Argon2, AssociatedData, ParamsBuilder, Version};

    #[test]
    fn section_5_3() {
        let params = ParamsBuilder::new()
            .m_cost(32)
            .t_cost(3)
            .p_cost(4)
            .data(AssociatedData::new(&[4; 12]).unwrap())
            .output_len(32)
            .build()
            .unwrap();
        let argon =
            Argon2::new_with_secret(&[3; 8], Algorithm::Argon2id, Version::V0x13, params).unwrap();
        let mut out = [0u8; 32];
        argon
            .hash_password_into(&[1; 32], &[2; 16], &mut out)
            .unwrap();
        assert_eq!(
            hex::encode(out),
            "0d640df58d78766c08c037a34a8b53c9d01ef0452d75b65eb52520e96b01e659"
        );
    }
}

mod aes_256_gcm_siv_rfc8452 {
    use super::*;
    use aes_gcm_siv::{
        aead::{Aead, KeyInit, Payload},
        Aes256GcmSiv, Nonce,
    };

    #[test]
    fn wycheproof() {
        let (mut valid, mut invalid) = (0, 0);
        for (_, t) in cases(&load("aes_gcm_siv_test")) {
            let cipher = Aes256GcmSiv::new_from_slice(&bytes(t, "key")).unwrap();
            let nonce = Nonce::try_from(bytes(t, "iv").as_slice()).unwrap();
            let (aad, msg) = (bytes(t, "aad"), bytes(t, "msg"));
            let mut sealed = bytes(t, "ct");
            sealed.extend(bytes(t, "tag"));
            let opened = cipher.decrypt(
                &nonce,
                Payload {
                    msg: &sealed,
                    aad: &aad,
                },
            );
            if t["result"] == "valid" {
                assert_eq!(opened.expect("opens"), msg, "tcId {}", t["tcId"]);
                let out = cipher
                    .encrypt(
                        &nonce,
                        Payload {
                            msg: &msg,
                            aad: &aad,
                        },
                    )
                    .unwrap();
                assert_eq!(out, sealed, "tcId {}", t["tcId"]);
                valid += 1;
            } else {
                assert!(opened.is_err(), "tcId {} opened", t["tcId"]);
                invalid += 1;
            }
        }
        assert!(valid > 50 && invalid > 10, "{valid} {invalid}");
    }
}

mod hkdf_sha384_rfc5869 {
    use super::*;
    use hkdf::Hkdf;
    use sha2::Sha384;

    #[test]
    fn wycheproof() {
        let (mut valid, mut invalid) = (0, 0);
        for (_, t) in cases(&load("hkdf_sha384_test")) {
            let size = usize::try_from(t["size"].as_u64().unwrap()).unwrap();
            let hk = Hkdf::<Sha384>::new(Some(&bytes(t, "salt")), &bytes(t, "ikm"));
            let mut okm = vec![0u8; size];
            let expanded = hk.expand(&bytes(t, "info"), &mut okm);
            if t["result"] == "valid" {
                expanded.expect("expands");
                assert_eq!(okm, bytes(t, "okm"), "tcId {}", t["tcId"]);
                valid += 1;
            } else {
                assert!(expanded.is_err(), "tcId {} accepted", t["tcId"]);
                invalid += 1;
            }
        }
        assert!(valid > 50 && invalid > 0, "{valid} {invalid}");
    }
}
