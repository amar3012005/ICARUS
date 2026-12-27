//! The signed bytes against the published test vectors, which `testdata/record_v2.py`
//! computes on its own from the text of SPEC.md.

use icarus_crypto::sig::Algorithm;
use icarus_ledger::{content_hashes, Record};
use serde_json::Value;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap().to_string()
}

fn number(v: &Value, key: &str) -> u64 {
    v[key].as_u64().unwrap()
}

fn wide<T: std::str::FromStr>(v: &Value, key: &str) -> T
where
    T::Err: std::fmt::Debug,
{
    v[key].as_str().unwrap().parse().unwrap()
}

#[test]
fn the_signed_bytes_match_the_published_vectors() {
    let vectors: Vec<Value> =
        serde_json::from_str(include_str!("../testdata/record-v2.json")).unwrap();
    assert_eq!(vectors.len(), 4);
    for v in vectors {
        let name = text(&v, "name");
        let vector: Vec<f32> = v["vector"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_f64().unwrap() as f32)
            .collect();
        let edges: Vec<(u32, u8, u8)> = v["edges"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                let n = |i: usize| e[i].as_u64().unwrap();
                (n(0) as u32, n(1) as u8, n(2) as u8)
            })
            .collect();
        let hash_key: Option<[u8; 32]> = v["hash_key"]
            .as_str()
            .map(|key| unhex(key).try_into().unwrap());
        let id: [u8; 16] = unhex(&text(&v, "id")).try_into().unwrap();
        let [signed_text, signed_vector, signed_edges] = content_hashes(
            hash_key.as_ref(),
            &id,
            number(&v, "generation"),
            text(&v, "text").as_bytes(),
            &vector,
            &edges,
        );
        let record = Record {
            keyed: hash_key.is_some(),
            tenant: text(&v, "tenant"),
            store: unhex(&text(&v, "store")).try_into().unwrap(),
            id,
            generation: number(&v, "generation"),
            layer: number(&v, "layer") as u8,
            created_at: wide(&v, "created_at"),
            valid_from: wide(&v, "valid_from"),
            text_hash: signed_text,
            vector_hash: signed_vector,
            edges_hash: signed_edges,
            epoch: number(&v, "epoch"),
            alg: Algorithm::parse_record(&text(&v, "alg")).unwrap(),
            key_id: text(&v, "key_id"),
            deleted: text(&v, "kind") == "tombstone",
            slot: number(&v, "slot") as u32,
            superseded: v["superseded"].as_bool().unwrap(),
            adopted: v["adopted"].as_bool().unwrap(),
            entity_bitmap: wide(&v, "entity_bitmap"),
        };
        assert_eq!(hex(&record.text_hash), text(&v, "text_sha384"), "{name}");
        assert_eq!(
            hex(&record.vector_hash),
            text(&v, "vector_sha384"),
            "{name}"
        );
        assert_eq!(hex(&record.edges_hash), text(&v, "edges_sha384"), "{name}");
        let message = record.encode();
        assert_eq!(hex(&message), text(&v, "message"), "{name}");
        assert_eq!(Record::decode(&message), Some(record), "{name}");

        // Exactly one encoding: nothing shorter or longer is taken for a record.
        assert_eq!(Record::decode(&message[..message.len() - 1]), None);
        let mut longer = message.clone();
        longer.push(0);
        assert_eq!(Record::decode(&longer), None);
    }
}
