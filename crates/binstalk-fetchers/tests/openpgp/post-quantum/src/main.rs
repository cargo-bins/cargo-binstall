//! Usage: generate-post-quantum <message>
//!
//! For three of RFC 9980's post-quantum algorithms, writes `<name>.asc`, a v6
//! certificate with only a signing primary key, and `<name>.sig`, its binary
//! detached signature of the message, as `gpg --detach-sign` would. The
//! SLH-DSA-SHAKE-128f and 256s keys are left out: they go through the same
//! code, and their certificates are 47 KB and 81 KB.

use std::{env, fs};

use pgp::{
    composed::{ArmorOptions, DetachedSignature, KeyType, SecretKeyParamsBuilder},
    ser::Serialize,
    types::{KeyVersion, Password, SigningKey},
};

fn main() {
    let [_, message] = &env::args().collect::<Vec<_>>()[..] else {
        panic!("usage: generate-post-quantum <message>");
    };
    let message = fs::read(message).unwrap();
    let mut rng = rand::thread_rng();
    for (name, key_type) in [
        ("mldsa65-ed25519", KeyType::MlDsa65Ed25519),
        ("mldsa87-ed448", KeyType::MlDsa87Ed448),
        ("slhdsa-shake128s", KeyType::SlhDsaShake128s),
    ] {
        let key = SecretKeyParamsBuilder::default()
            .version(KeyVersion::V6)
            .key_type(key_type)
            .can_sign(true)
            .primary_user_id(format!("binstall-test-{name} <{name}@example.com>"))
            .build()
            .unwrap()
            .generate(&mut rng)
            .unwrap();
        let cert = key.to_public_key().to_armored_string(ArmorOptions::default());
        fs::write(format!("{name}.asc"), cert.unwrap()).unwrap();
        let sig = DetachedSignature::sign_binary_data(
            &mut rng,
            &*key,
            &Password::empty(),
            key.hash_alg(),
            &message[..],
        )
        .unwrap();
        fs::write(format!("{name}.sig"), sig.to_bytes().unwrap()).unwrap();
    }
}
