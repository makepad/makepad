#![forbid(unsafe_code)]
use makepad_web_crypto::*;
use std::cell::Cell;

fn hex(s: &str) -> Vec<u8> {
    s.as_bytes().chunks_exact(2).map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap()).collect()
}
fn rng(out: &mut [u8]) -> std::io::Result<()> {
    thread_local! { static COUNTER:Cell<u64>=const {Cell::new(0)}; }
    for part in out.chunks_mut(32) {
        let i = COUNTER.with(|c| {
            let i = c.get();
            c.set(i + 1);
            i
        });
        part.copy_from_slice(&digest(HashAlg::Sha256, &i.to_be_bytes())[..part.len()]);
    }
    Ok(())
}
fn pair(alg: &KeyAlgorithm, usages: u16) -> (StoredCryptoKey, StoredCryptoKey) {
    let GeneratedKey::Pair { public, private } = generate_key(alg, true, KeyUsages(usages), rng).unwrap() else {
        panic!("expected a keypair")
    };
    (public, private)
}
fn aes(mode: AesMode, b: &[u8], u: u16) -> StoredCryptoKey {
    import_key(
        KeyFormat::Raw,
        &ImportData::Bytes(b.to_vec()),
        &KeyAlgorithm::Aes { mode, length_bits: 0 },
        true,
        KeyUsages(u),
    )
    .unwrap()
}

#[test]
fn sha_family_and_hmac_rfc_vectors() {
    for (alg, a, b) in [
        (HashAlg::Sha1, "a9993e364706816aba3e25717850c26c9cd0d89d",
         "b617318655057264e28bc0b6fb378c8ef146be00"),
        (HashAlg::Sha256, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
         "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"),
        (HashAlg::Sha384, "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7",
         "afd03944d84895626b0825f4ab46907f15f9dadbe4101ec682aa034c7cebc59cfaea9ea9076ede7f4af152e8b2fa9cb6"),
        (HashAlg::Sha512, "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
         "87aa7cdea5ef619d4ff0b4241a1d6cb02379f4e2ce4ec2787ad0b30545e17cdedaa833b7d6b8a702038b274eaea3f4e4be9d914eeb61f1702e696c203a126854"),
    ] {
        assert_eq!(digest(alg,b"abc"),hex(a));
        assert_eq!(hmac(alg,&[11;20],&[b"Hi ",b"There"]),hex(b));
    }
}

#[test]
fn hkdf_and_pbkdf2_rfc_vectors() {
    for (alg, a, b) in [
        (
            HashAlg::Sha1,
            "d6000ffb5b50bd3970b260017798fb9c8df9ce2e2c16b6cd709cca07dc3cf9cf26d6c6d750d0aaf5ac94",
            "ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957cae93136266537a8d7bf4b76",
        ),
        (
            HashAlg::Sha256,
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865",
            "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43",
        ),
        (
            HashAlg::Sha384,
            "9b5097a86038b805309076a44b3a9f38063e25b516dcbf369f394cfab43685f748b6457763e4f0204fc5",
            "54f775c6d790f21930459162fc535dbf04a939185127016a04176a0730c6f1f4",
        ),
        (
            HashAlg::Sha512,
            "832390086cda71fb47625bb5ceb168e4c8e26a1a16ed34d9fc7fe92c1481579338da362cb8d9f925d7cb",
            "e1d9c16aa681708a45f5c7c4e215ceb66e011a2e9f0040713f18aefdb866d53c",
        ),
    ] {
        assert_eq!(
            hkdf(alg, &[11; 22], &(0..13).collect::<Vec<_>>(), &(240..250).collect::<Vec<_>>(), 42).unwrap(),
            hex(a)
        );
        assert_eq!(pbkdf2(alg, b"password", b"salt", 2, 32).unwrap(), hex(b));
        assert!(pbkdf2(alg, b"password", b"salt", 0, 32).is_err());
    }
}
#[test]
fn aes_gcm_cbc_ctr_kw_nist_vectors() {
    for (key_size, iv_size, answer) in [
        (16, 12, "0388dace60b6a392f328c2b971b2fe78ab6e47d42cec13bdf53a67b21257bddf"),
        (16, 16, "a3b22b8449afafbcd6c09f2cfa9de2bed8b820bab954bd1647d8a9c3d534e7a3"),
        (16, 60, "e18c04e5f82715254445f1e219212f6fb1256f66bdd7f99794290b71853f5791"),
        (24, 12, "98e7247c07f0fe411c267e4384b0f6002ff58d80033927ab8ef4d4587514f0fb"),
        (32, 12, "cea7403d4d606b6e074ec5d3baf39d18d0d1c8a799996bf0265b98b5d48ab919"),
        (32, 60, "32008a60788736a6a18c292f0a75774558231f28195bc815aa45fcca05300dd5"),
    ] {
        let key = aes(AesMode::Gcm, &vec![0; key_size], 3);
        for tag_bits in [32, 64, 96, 104, 112, 120, 128] {
            let p = EncryptParams::Gcm { iv: vec![0; iv_size], aad: vec![], tag_bits };
            let mut ct = encrypt(&key, &p, &[0; 16], rng).unwrap();
            assert_eq!(ct, hex(answer)[..16 + usize::from(tag_bits / 8)]);
            assert_eq!(decrypt(&key, &p, &ct, rng).unwrap(), [0; 16]);
            *ct.last_mut().unwrap() ^= 1;
            assert!(decrypt(&key, &p, &ct, rng).is_err());
        }
    }
    let key = aes(AesMode::Gcm, &hex("feffe9928665731c6d6a8f9467308308"), 3);
    let params = EncryptParams::Gcm {
        iv: hex("cafebabefacedbaddecaf888"),
        aad: hex("feedfacedeadbeeffeedfacedeadbeefabaddad2"),
        tag_bits: 128,
    };
    let message = hex(concat!(
        "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72",
        "1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39"
    ));
    assert_eq!(
        encrypt(&key, &params, &message, rng).unwrap(),
        hex(concat!(
            "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e",
            "21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091",
            "5bc94fbc3221a5db94fae95ae7121a47"
        )),
        "NIST GCM with partial AAD and plaintext blocks"
    );
    let raw = hex("2b7e151628aed2a6abf7158809cf4f3c");
    let plain = hex("6bc1bee22e409f96e93d7e117393172a");
    let key = aes(AesMode::Cbc, &raw, 3);
    let p = EncryptParams::Cbc { iv: (0..16).collect() };
    let mut ct = encrypt(&key, &p, &plain, rng).unwrap();
    assert_eq!(ct[..16], hex("7649abac8119b246cee98e9b12e9197d"));
    assert_eq!(decrypt(&key, &p, &ct, rng).unwrap(), plain);
    ct[15] ^= 16;
    assert!(decrypt(&key, &p, &ct, rng).is_err());
    let key = aes(AesMode::Ctr, &raw, 3);
    let p = EncryptParams::Ctr { counter: (240..=255).collect(), length: 8 };
    assert_eq!(encrypt(&key, &p, &plain, rng).unwrap(), hex("874d6191b620e3261bef6864990db6ce"));
    assert!(encrypt(&key, &p, &[0; 4096], rng).is_ok());
    assert!(encrypt(&key, &p, &[0; 4097], rng).is_err());
    let key = aes(AesMode::Kw, &(0..16).collect::<Vec<_>>(), 192);
    let p = EncryptParams::Kw;
    let input = hex("00112233445566778899aabbccddeeff");
    let mut kw = wrap_bytes(&key, &p, &input, rng).unwrap();
    assert_eq!(kw, hex("1fa68b0a8112b447aef34bd8fb5a7b829d3e862371d2cfe5"));
    assert_eq!(unwrap_bytes(&key, &p, &kw, rng).unwrap(), input);
    kw[0] ^= 1;
    assert!(unwrap_bytes(&key, &p, &kw, rng).is_err());
}
#[test]
fn ecdsa_ecdh_p256_p384_and_invalid_curve_rejection() {
    for (curve, hash) in [(NamedCurve::P256, HashAlg::Sha384), (NamedCurve::P384, HashAlg::Sha256)] {
        let alg = KeyAlgorithm::Ec { kind: EcAlgKind::Ecdsa, curve };
        let (vk, sk) = pair(&alg, 12);
        let param = SignParams::Ecdsa(hash);
        let sig = sign(&sk, &param, b"sample", rng).unwrap();
        assert_eq!(sig.len(), 2 * curve.bytes());
        assert!(verify(&vk, &param, &sig, b"sample").unwrap());
        assert!(!verify(&vk, &param, &sig, b"different").unwrap());
        let alg = KeyAlgorithm::Ec { kind: EcAlgKind::Ecdh, curve };
        let (a_pub, a) = pair(&alg, 32);
        let (b_pub, b) = pair(&alg, 32);
        let ab = derive_bits(&a, &DeriveParams::Ecdh(&b_pub), None).unwrap();
        assert_eq!(ab, derive_bits(&b, &DeriveParams::Ecdh(&a_pub), None).unwrap());
        let ImportData::Bytes(mut raw) = export_key(KeyFormat::Raw, &a_pub).unwrap() else { unreachable!() };
        raw[1] ^= 1;
        for bad in [raw, vec![0], vec![255; 1 + 2 * curve.bytes()]] {
            assert!(import_key(KeyFormat::Raw, &ImportData::Bytes(bad), &alg, true, KeyUsages(0)).is_err());
        }
    }
    // RFC 6979 A.2.5 checks the nonce and complete raw signature against an independent value.
    fn sample(out: &mut [u8]) -> std::io::Result<()> {
        out.copy_from_slice(&hex("c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721"));
        Ok(())
    }
    let alg = KeyAlgorithm::Ec { kind: EcAlgKind::Ecdsa, curve: NamedCurve::P256 };
    let GeneratedKey::Pair { private, .. } = generate_key(&alg, true, KeyUsages(4), sample).unwrap() else {
        unreachable!()
    };
    assert_eq!(
        sign(&private, &SignParams::Ecdsa(HashAlg::Sha256), b"sample", rng).unwrap(),
        hex(concat!(
            "efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716",
            "f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8"
        ))
    );
    fn sample384(out: &mut [u8]) -> std::io::Result<()> {
        out.copy_from_slice(&hex(concat!(
            "6B9D3DAD2E1B8C1C05B19875B6659F4DE23C3B667BF297BA",
            "9AA47740787137D896D5724E4C70A825F872C9EA60D2EDF5"
        )));
        Ok(())
    }
    let alg = KeyAlgorithm::Ec { kind: EcAlgKind::Ecdsa, curve: NamedCurve::P384 };
    let GeneratedKey::Pair { private, .. } = generate_key(&alg, true, KeyUsages(4), sample384).unwrap() else {
        unreachable!()
    };
    assert_eq!(
        sign(&private, &SignParams::Ecdsa(HashAlg::Sha256), b"sample", rng).unwrap(),
        hex(concat!(
            "21B13D1E013C7FA1392D03C5F99AF8B30C570C6F98D4EA8E354B63A21D3DAA33",
            "BDE1E888E63355D92FA2B3C36D8FB2CD",
            "F3AA443FB107745BF4BD77CB3891674632068A10CA67E3D45DB2266FA7D1FEEB",
            "EFDC63ECCD1AC42EC0CB8668A4FA0AB0"
        )),
        "RFC 6979 A.2.6 P-384 / SHA-256"
    );
}
#[test]
fn rsa_oaep_pkcs1_pss_and_jwk_spki_pkcs8_roundtrip() {
    let alg =
        |kind| KeyAlgorithm::Rsa { kind, modulus_length: 2048, public_exponent: vec![1, 0, 1], hash: HashAlg::Sha256 };
    // RFC 7515 Appendix A.2, including its original compact signing input.
    let mut jwk = JsonWebKey::default();
    let n = concat!(
        "ofgWCuLjybRlzo0tZWJjNiuSfb4p4fAkd_wWJcyQoTbji9k0l8W26mPddx",
        "HmfHQp-Vaw-4qPCJrcS2mJPMEzP1Pt0Bm4d4QlL-yRT-SFd2lZS-pCgNMs",
        "D1W_YpRPEwOWvG6b32690r2jZ47soMZo9wGzjb_7OMg0LOL-bSf63kpaSH",
        "SXndS5z5rexMdbBYUsLA9e-KXBdQOS-UTo7WTBEMa2R2CapHg665xsmtdV",
        "MTBQY4uDZlxvb3qCo5ZwKh9kG4LT6_I5IhlJH7aGhyxXFvUK-DWNmoudF8",
        "NAco9_h9iaGNj8q2ethFkMLs91kzk2PAcDTW9gb54h4FRWyuXpoQ"
    );
    for (name, value) in [("kty", "RSA"), ("alg", "RS256"), ("n", n), ("e", "AQAB")] {
        jwk.fields.insert(name.into(), value.into());
    }
    let public =
        import_key(KeyFormat::Jwk, &ImportData::Jwk(jwk), &alg(RsaAlgKind::Pkcs1), true, KeyUsages(8)).unwrap();
    let input = concat!(
        "eyJhbGciOiJSUzI1NiJ9.",
        "eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFt",
        "cGxlLmNvbS9pc19yb290Ijp0cnVlfQ"
    );
    let sig = makepad_base64::base64_decode(
        concat!(
            "cC4hiUPoj9Eetdgtv3hF80EGrhuB__dzERat0XF9g2VtQgr9PJbu3XOiZj5RZmh7",
            "AAuHIm4Bh-0Qc_lF5YKt_O8W2Fp5jujGbds9uJdbF9CUAr7t1dnZcAcQjbKBYNX4",
            "BAynRFdiuB--f_nZLgrnbyTyWzO75vRK5h6xBArLIARNPvkSjtQBMHlb1L07Qe7K",
            "0GarZRmB_eSN9383LcOLn6_dO--xi12jzDwusC-eOkHWEsqtFZESc6BfI7noOPqv",
            "hJ1phCnvWh6IeYI2w9QOYEUipUTI8np6LbgGY9Fs98rqVt5AXLIhWkWywlVmtVrB",
            "p0igcN_IoypGlUPQGe77Rw=="
        )
        .as_bytes(),
    )
    .unwrap();
    assert!(verify(&public, &SignParams::Pkcs1, &sig, input.as_bytes()).unwrap(), "RFC 7515 RS256");
    let (vk, sk) = pair(&alg(RsaAlgKind::Pkcs1), 12);
    let pkcs8 = export_key(KeyFormat::Pkcs8, &sk).unwrap();
    let spki = export_key(KeyFormat::Spki, &vk).unwrap();
    for (kind, params) in [
        (RsaAlgKind::Pkcs1, SignParams::Pkcs1),
        (RsaAlgKind::Pss, SignParams::Pss { salt_length: 0 }),
        (RsaAlgKind::Pss, SignParams::Pss { salt_length: 32 }),
    ] {
        let alg = alg(kind);
        let signer = import_key(KeyFormat::Pkcs8, &pkcs8, &alg, true, KeyUsages(4)).unwrap();
        let verifier = import_key(KeyFormat::Spki, &spki, &alg, true, KeyUsages(8)).unwrap();
        let sig = sign(&signer, &params, b"web crypto", rng).unwrap();
        assert!(verify(&verifier, &params, &sig, b"web crypto").unwrap());
        assert!(!verify(&verifier, &params, &sig, b"web cryptO").unwrap());
        let KeyMaterial::RsaPublic { n, e } = &verifier.material else { unreachable!() };
        let md = digest(HashAlg::Sha256, b"web crypto");
        let hash = makepad_os_net::rsa::HashAlg::Sha256;
        if kind == RsaAlgKind::Pkcs1 {
            assert!(makepad_os_net::rsa::rsa_pkcs1_verify(n, e, hash, &md, &sig));
        } else if matches!(params, SignParams::Pss { salt_length: 32 }) {
            assert!(makepad_os_net::rsa::rsa_pss_verify(n, e, hash, &md, &sig));
        }
    }
    let alg = alg(RsaAlgKind::Oaep);
    let enc = import_key(KeyFormat::Spki, &spki, &alg, true, KeyUsages(1)).unwrap();
    let dec = import_key(KeyFormat::Pkcs8, &pkcs8, &alg, true, KeyUsages(2)).unwrap();
    for (key, fmt, expected) in [(&enc, KeyFormat::Spki, &spki), (&dec, KeyFormat::Pkcs8, &pkcs8)] {
        let jwk = export_key(KeyFormat::Jwk, key).unwrap();
        let imported = import_key(KeyFormat::Jwk, &jwk, &alg, true, key.usages).unwrap();
        assert_eq!(&export_key(fmt, &imported).unwrap(), expected);
        let ImportData::Bytes(mut der) = expected.clone() else { unreachable!() };
        der.push(0);
        assert!(import_key(fmt, &ImportData::Bytes(der), &alg, true, key.usages).is_err());
    }
    let p = EncryptParams::Oaep { label: b"label".to_vec() };
    let mut ct = encrypt(&enc, &p, b"session", rng).unwrap();
    assert_eq!(decrypt(&dec, &p, &ct, rng).unwrap(), b"session");
    assert!(decrypt(&dec, &EncryptParams::Oaep { label: vec![] }, &ct, rng).is_err());
    ct[100] ^= 1;
    assert!(decrypt(&dec, &p, &ct, rng).is_err());
}
