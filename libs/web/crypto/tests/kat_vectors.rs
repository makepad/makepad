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
    // RFC 6070: two output blocks with many chained SHA-1 rounds.
    assert_eq!(
        pbkdf2(HashAlg::Sha1, b"passwordPASSWORDpassword", b"saltSALTsaltSALTsaltSALTsaltSALTsalt", 4096, 25).unwrap(),
        hex("3d2eec4fe41c849b80c8d83662c0e44a8b291a964cf2f07038")
    );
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

/// RFC 6979 A.2.7: P-521 with SHA-512 over "sample".
#[test]
fn p521_rfc6979_vector_and_compressed_points() {
    let d = hex("00fad06daa62ba3b25d2fb40133da757205de67f5bb0018fee8c86e1b68c7e75caa896eb32f1f47c70855836a6d16fcc1466f6d8fbec67db89ec0c08b0e996b83538");
    let x = hex("01894550d0785932e00eaa23b694f213f8c3121f86dc97a04e5a7167db4e5bcd371123d46e45db6b5d5370a7f20fb633155d38ffa16d2bd761dcac474b9a2f5023a4");
    let expected = hex("00c328fafcbd79dd77850370c46325d987cb525569fb63c5d3bc53950e6d4c5f174e25a1ee9017b5d450606add152b534931d7d4e8455cc91f9b15bf05ec36e377fa00617cce7cf5064806c467f678d3b4080d6f1cc50af26ca209417308281b68af282623eaa63e5b5c0723d8b8c37ff0777b1a20f8ccb1dccc43997f1ee0e44da4a67a");
    let algorithm = KeyAlgorithm::Ec { kind: EcAlgKind::Ecdsa, curve: NamedCurve::P521 };
    // PKCS#8 without the optional public point.
    let pkcs8 = [hex("3060020100301006072a8648ce3d020106052b81040023044930470201010442"), d].concat();
    let private = import_key(KeyFormat::Pkcs8, &ImportData::Bytes(pkcs8), &algorithm, true, KeyUsages(KeyUsages::SIGN))
        .unwrap();
    let signature = sign(&private, &SignParams::Ecdsa(HashAlg::Sha512), b"sample", rng).unwrap();
    assert_eq!(signature, expected);
    let ExportData::Jwk(jwk) = export_key(KeyFormat::Jwk, &private).unwrap() else { panic!("expected a JWK") };
    assert_eq!(jwk.fields["crv"], "P-521");
    for curve in [NamedCurve::P256, NamedCurve::P384, NamedCurve::P521] {
        let algorithm = KeyAlgorithm::Ec { kind: EcAlgKind::Ecdsa, curve };
        let (public, _) = pair(&algorithm, KeyUsages::SIGN | KeyUsages::VERIFY);
        let ExportData::Bytes(point) = export_key(KeyFormat::Raw, &public).unwrap() else { panic!("expected bytes") };
        let mut compressed = point[..1 + curve.bytes()].to_vec();
        compressed[0] = 2 + (point[point.len() - 1] & 1);
        let again = import_key(KeyFormat::Raw, &ImportData::Bytes(compressed), &algorithm, true, KeyUsages(0)).unwrap();
        assert_eq!(export_key(KeyFormat::Raw, &again).unwrap(), ExportData::Bytes(point));
    }
    let ExportData::Bytes(spki) = export_key(KeyFormat::Spki, &private_public(&private, &algorithm)).unwrap() else {
        panic!("expected bytes")
    };
    assert_eq!(spki[spki.len() - 132..spki.len() - 66], x);
}
/// The public half of a private EC key, through its JWK.
fn private_public(private: &StoredCryptoKey, algorithm: &KeyAlgorithm) -> StoredCryptoKey {
    let ExportData::Jwk(mut jwk) = export_key(KeyFormat::Jwk, private).unwrap() else { panic!("expected a JWK") };
    jwk.fields.remove("d");
    jwk.key_ops = None;
    import_key(KeyFormat::Jwk, &ImportData::Jwk(jwk), algorithm, true, KeyUsages(KeyUsages::VERIFY)).unwrap()
}

#[test]
fn x25519_rfc7748_agreement() {
    // RFC 7748 6.1.
    let alice = hex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
    let bob = hex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f");
    let shared = hex("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");
    let algorithm = KeyAlgorithm::Okp { curve: OkpCurve::X25519 };
    let pkcs8 = [hex("302e020100300506032b656e04220420"), alice].concat();
    let usages = KeyUsages(KeyUsages::DERIVE_BITS);
    let private = import_key(KeyFormat::Pkcs8, &ImportData::Bytes(pkcs8), &algorithm, true, usages).unwrap();
    let import = |x: Vec<u8>| import_key(KeyFormat::Raw, &ImportData::Bytes(x), &algorithm, true, KeyUsages(0));
    let peer = import(bob).unwrap();
    assert_eq!(derive_bits(&private, &DeriveParams::Okp(&peer), None).unwrap(), shared);
    assert_eq!(derive_bits(&private, &DeriveParams::Okp(&peer), Some(0)).unwrap(), Vec::<u8>::new());
    let zero = import(vec![0; 32]).unwrap();
    assert!(matches!(
        derive_bits(&private, &DeriveParams::Okp(&zero), None),
        Err(CryptoError::OperationError(_))
    ));
}

#[test]
fn pbkdf2_keyed_states_match_chained_hmac() {
    for alg in [HashAlg::Sha1, HashAlg::Sha256, HashAlg::Sha384, HashAlg::Sha512] {
        for password in [&b""[..], b"password", &[7; 200]] {
            let mut u = hmac(alg, password, &[b"salt", &1u32.to_be_bytes()]);
            let mut expected = u.clone();
            for _ in 1..3 {
                u = hmac(alg, password, &[&u]);
                expected.iter_mut().zip(&u).for_each(|(a, b)| *a ^= b);
            }
            assert_eq!(pbkdf2(alg, password, b"salt", 3, alg.bytes()).unwrap(), expected);
        }
    }
}

#[test]
fn errors_are_reported_in_specification_order() {
    let syntax = |r: Result<StoredCryptoKey>| assert!(matches!(r, Err(CryptoError::SyntaxError(_))));
    let p256 = KeyAlgorithm::Ec { kind: EcAlgKind::Ecdh, curve: NamedCurve::P256 };
    let junk = ImportData::Bytes(vec![1, 2, 3]);
    // Bad usages come before bad key data.
    syntax(import_key(KeyFormat::Spki, &junk, &p256, true, KeyUsages(KeyUsages::ENCAPSULATE_KEY)));
    assert!(matches!(
        import_key(KeyFormat::Spki, &junk, &p256, true, KeyUsages(0)),
        Err(CryptoError::DataError(_))
    ));
    let aes = KeyAlgorithm::Aes { mode: AesMode::Gcm, length_bits: 64 };
    assert!(matches!(generate_key(&aes, true, KeyUsages(KeyUsages::SIGN), rng), Err(CryptoError::SyntaxError(_))));
    assert!(matches!(generate_key(&aes, true, KeyUsages(0), rng), Err(CryptoError::OperationError(_))));
    let kdf = import_key(
        KeyFormat::Raw,
        &ImportData::Bytes(vec![1; 16]),
        &KeyAlgorithm::Hkdf,
        false,
        KeyUsages(KeyUsages::DERIVE_BITS),
    )
    .unwrap();
    // exportKey checks that the algorithm supports export before `extractable`.
    assert!(matches!(export_key(KeyFormat::Raw, &kdf), Err(CryptoError::NotSupported(_))));
    let params = DeriveParams::Hkdf { hash: HashAlg::Sha256, salt: vec![], info: vec![] };
    assert!(derive_bits(&kdf, &params, Some(0)).unwrap().is_empty());
}

fn secret(alg: KeyAlgorithm, bytes: &[u8], usages: u16) -> StoredCryptoKey {
    let data = ImportData::Bytes(bytes.to_vec());
    import_key(KeyFormat::RawSecret, &data, &alg, false, KeyUsages(usages)).unwrap()
}

#[test]
fn keccak_blake2_and_argon2_vectors() {
    let sha3 = digest_with(&DigestAlg::Sha3(256), b"abc").unwrap();
    assert_eq!(sha3, hex("3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532"));
    let shake = DigestAlg::CShake { strength: 128, length_bits: 256, function_name: vec![], customization: vec![] };
    assert_eq!(
        digest_with(&shake, b"abc").unwrap(),
        hex("5881092dd818bf5cf8a3ddb793fbcba74097d5c526a6d35f97b83351940f2cc8")
    );
    let kt = DigestAlg::Kangaroo { strength: 128, length_bits: 256, customization: vec![] };
    assert_eq!(digest_with(&kt, b"").unwrap(), hex("1ac2d450fc3b4205d19da7bfca1b37513c0803577ac7167f06fe2ce1f0ef39e5"));
    // NIST KMAC sample 1.
    let key: Vec<u8> = (0x40..0x60).collect();
    let alg = KeyAlgorithm::Kmac { strength: 128, length_bits: 0 };
    let params = SignParams::Kmac { strength: 128, length_bits: 256, customization: vec![] };
    assert_eq!(
        sign(&secret(alg, &key, KeyUsages::SIGN), &params, &[0, 1, 2, 3], rng).unwrap(),
        hex("e5780b0d3ea6f7d3a429c5706aa43a00fadbd7d49628839e3187243f456ee14e")
    );
    // RFC 9106 §5.
    let params = |variant| DeriveParams::Argon2 {
        variant,
        params: Argon2Params {
            nonce: vec![2; 16],
            parallelism: 4,
            memory: 32,
            passes: 3,
            secret: vec![3; 8],
            data: vec![4; 12],
        },
    };
    for (variant, expected) in [
        (Argon2Variant::D, "512b391b6f1162975371d30919734294f868e3be3984f3c1a13a4db9fabe4acb"),
        (Argon2Variant::I, "c814d9d1dc7f37aa13f0d77f2494bda1c8de6b016dd388d29952a4c4672b6ce8"),
        (Argon2Variant::Id, "0d640df58d78766c08c037a34a8b53c9d01ef0452d75b65eb52520e96b01e659"),
    ] {
        let key = secret(KeyAlgorithm::Argon2 { variant }, &[1; 32], KeyUsages::DERIVE_BITS);
        assert_eq!(derive_bits(&key, &params(variant), Some(256)).unwrap(), hex(expected), "{variant:?}");
    }
}

#[test]
fn ocb_rfc7253_and_chacha_roundtrip() {
    let key: Vec<u8> = (0..16).collect();
    let usages = KeyUsages::ENCRYPT | KeyUsages::DECRYPT;
    let ocb = secret(KeyAlgorithm::Aes { mode: AesMode::Ocb, length_bits: 0 }, &key, usages);
    let params = EncryptParams::Ocb { iv: hex("bbaa99887766554433221101"), aad: (0..8).collect(), tag_bits: 128 };
    let plain: Vec<u8> = (0..8).collect();
    let sealed = encrypt(&ocb, &params, &plain, rng).unwrap();
    assert_eq!(sealed, hex("6820b3657b6f615a5725bda0d3b4eb3a257c9af1f8f03009"));
    assert_eq!(decrypt(&ocb, &params, &sealed, rng).unwrap(), plain);
    let chacha = secret(KeyAlgorithm::ChaCha20Poly1305, &[7; 32], usages);
    let params = EncryptParams::ChaCha { iv: vec![1; 12], aad: vec![2] };
    let sealed = encrypt(&chacha, &params, &plain, rng).unwrap();
    assert_eq!(decrypt(&chacha, &params, &sealed, rng).unwrap(), plain);
}

#[test]
fn edwards_and_x448_rfc_vectors() {
    // RFC 8032 §7.4, the blank message.
    let secret_key = hex(
        "6c82a562cb808d10d632be89c8513ebf6c929f34ddfa8c9f63c9960ef6e348a3528c8a3fcc2f044e39a3fc5b94492f8f\
         032e7549a20098f95b",
    );
    let alg = KeyAlgorithm::Okp { curve: OkpCurve::Ed448 };
    let pkcs8 = [hex("3047020100300506032b6571043b0439"), secret_key].concat();
    let private =
        import_key(KeyFormat::Pkcs8, &ImportData::Bytes(pkcs8), &alg, true, KeyUsages(KeyUsages::SIGN)).unwrap();
    let public = get_public_key(&private, KeyUsages(KeyUsages::VERIFY)).unwrap();
    assert_eq!(
        export_key(KeyFormat::Raw, &public).unwrap(),
        ImportData::Bytes(hex(
            "5fd7449b59b461fd2ce787ec616ad46a1da1342485a70e1f8a0ea75d80e96778edf124769b46c7061bd6783df1e50f6c\
             d1fa1abeafe8256180"
        ))
    );
    let params = SignParams::EdDsa(OkpCurve::Ed448);
    let signature = sign(&private, &params, b"", rng).unwrap();
    assert_eq!(
        signature,
        hex("533a37f6bbe457251f023c0d88f976ae2dfb504a843e34d2074fd823d41a591f2b233f034f628281f2fd7a22ddd47d78\
             28c59bd0a21bfd3980ff0d2028d4b18a9df63e006c5d1c2d345b925d8dc00b4104852db99ac5c7cdda8530a113a0f4db\
             b61149f05a7363268c71d95808ff2e652600")
    );
    assert!(verify(&public, &params, &signature, b"").unwrap());
    assert!(!verify(&public, &params, &signature, b"x").unwrap());
    // RFC 7748 §6.2.
    let alg = KeyAlgorithm::Okp { curve: OkpCurve::X448 };
    let pkcs8 = [
        hex("3046020100300506032b656f043a0438"),
        hex("9a8f4925d1519f5775cf46b04b5800d4ee9ee8bae8bc5565d498c28dd9c9baf574a9419744897391006382a6f127ab1d9ac2d8c0a598726b"),
    ]
    .concat();
    let alice =
        import_key(KeyFormat::Pkcs8, &ImportData::Bytes(pkcs8), &alg, false, KeyUsages(KeyUsages::DERIVE_BITS)).unwrap();
    let bob = hex("3eb7a829b0cd20f5bcfc0b599b6feccf6da4627107bdb0d4f345b43027d8b972fc3e34fb4232a13ca706dcb57aec3dae07bdc1c67bf33609");
    let bob = import_key(KeyFormat::Raw, &ImportData::Bytes(bob), &alg, false, KeyUsages(0)).unwrap();
    assert_eq!(
        derive_bits(&alice, &DeriveParams::Okp(&bob), None).unwrap(),
        hex("07fff4181ac6cc95ec1c16a94a0f74d12da232ce40a77552281d282bb60c0b56fd2464c335543936521c24403085d59a449a5037514a879d")
    );
}

/// The public keys that the published seeds stand for, as SHA-256 of their encodings.
#[test]
fn post_quantum_keys_and_round_trips() {
    for (kind, seed, expected) in [
        (PqKind::MlKem512, "a526c1a4847a68ad53d6e31fe7b798e4608c4117538308cdf5c07ae2f45e866d763cadcb194bbd901625a3354e95b95082eba1318da00b2898128e1e38fc81d3", "05da6bf3c3214ffeb92feed9676872406a98b683a14f17b4adae5abb5256686c"),
        (PqKind::MlKem768, "a6c81d64c63050a48fd7026c6aa2e76b6f8f020eb7fd9c115bd54bc87059f337c909f0aac05634e47a10498b1e0be0758f027c153f5bd25ea07b63bdac3debbf", "ff808255d773257122a4d6ed48589a9e210bee2186a68ee880fbb6270e659bd2"),
        (PqKind::MlKem1024, "9875b2e6b586f481a77da608b55fced28870db7d06767a5326f439cd32623b2ee8421191ccfca2b97474f21c84c1fb4127036591ae15c390ea0e9e2031398e71", "13f1bfe5bf3fbc7586a325b41ffb0e368c950dc21a425b97cd30a3b8aa033cc7"),
        (PqKind::MlDsa44, "99155f633096da7cbe087a8948b84f767b10f901c823c240b1dd2bc87005c93e", "4d57af75764e4550564150f6e3033cd6fec18f43e566e7d45b1424876bb5070a"),
        (PqKind::MlDsa65, "84a4894b7b46a4b2039cce10c31a85bab0c36630fe231d42671143982607828b", "4b473850530cb7ad97ec77e8bd636e8766709c9e94b57934cd3a4ad7d7e5453c"),
        (PqKind::MlDsa87, "a1506d914c6d658c7527e43397dd6d4c25f6a47974335a4cd03bfe6983441251", "7a4f48e6e8afd10e2bd0f815f06ef4791573ebb42cfccef16c5e1617990f9f73"),
        (PqKind::MlKem768P256, ZERO_SEED, "2627712d7aa5b010d292dfaef982ff9dd66ccdadb35804780b9d891c7fe29526"),
        (PqKind::MlKem768X25519, ZERO_SEED, "3bb0b003f553f49f38bab31546b7f4fdd323c74cbf4aaf97d9703ede4e83eff7"),
        (PqKind::MlKem1024P384, ZERO_SEED, "9275d0f9dfe19bd24a15364a9e010baf1ec4b78211c03263c3d6a94025de98f8"),
    ] {
        let alg = KeyAlgorithm::Pq { kind };
        let usages = alg.allowed(KeyType::Private);
        let data = ImportData::Bytes(hex(seed));
        let private = import_key(KeyFormat::RawSeed, &data, &alg, true, KeyUsages(usages)).unwrap();
        let public = get_public_key(&private, KeyUsages(alg.allowed(KeyType::Public))).unwrap();
        let ImportData::Bytes(encoded) = export_key(KeyFormat::RawPublic, &public).unwrap() else { panic!() };
        assert_eq!(digest(HashAlg::Sha256, &encoded), hex(expected), "{}", kind.name());
        if kind.is_kem() {
            let (shared, ciphertext) = encapsulate(&public, KeyUsages::ENCAPSULATE_BITS, rng).unwrap();
            let usage = KeyUsages::DECAPSULATE_BITS;
            assert_eq!(decapsulate(&private, usage, &ciphertext).unwrap(), shared, "{}", kind.name());
            let mut tampered = ciphertext;
            tampered[0] ^= 1;
            assert_ne!(decapsulate(&private, usage, &tampered).ok(), Some(shared));
        } else {
            let params = SignParams::MlDsa { kind, context: b"context".to_vec() };
            let signature = sign(&private, &params, b"message", rng).unwrap();
            assert!(verify(&public, &params, &signature, b"message").unwrap(), "{}", kind.name());
            assert!(!verify(&public, &params, &signature, b"massage").unwrap());
        }
    }
}
const ZERO_SEED: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[test]
fn sha_and_aes_chunk_boundaries() {
    let mut plain: Vec<_> = (0..(1 << 16) + 19).map(|i| i as u8).collect();
    for hash in [HashAlg::Sha1, HashAlg::Sha256, HashAlg::Sha384, HashAlg::Sha512] {
        assert_eq!(digest_chunks(hash, plain.chunks(127)), digest(hash, &plain));
    }
    let engine = SubtleEngine::default();
    plain.reserve_exact(16);
    for (mode, params) in [
        (AesMode::Cbc, EncryptParams::Cbc { iv: vec![0; 16] }),
        (AesMode::Ctr, EncryptParams::Ctr { counter: vec![255; 16], length: 13 }),
        (AesMode::Gcm, EncryptParams::Gcm { iv: vec![0; 15], aad: vec![7; 17], tag_bits: 104 }),
    ] {
        let key = aes(mode, &[1; 16], 3);
        let start = plain.as_ptr();
        let ct = engine.encrypt_owned(&key, &params, plain, rng).unwrap();
        assert_eq!(ct.as_ptr(), start);
        assert_ne!(&ct[..16], &ct[1 << 16..(1 << 16) + 16]);
        plain = engine.decrypt_owned(&key, &params, ct, rng).unwrap();
        assert_eq!(plain.as_ptr(), start);
        assert_eq!(plain.len(), (1 << 16) + 19);
        assert!(plain.iter().enumerate().all(|(i, &v)| v == i as u8));
    }
    engine.cancel();
    let key = aes(AesMode::Cbc, &[1; 16], 3);
    assert!(engine.encrypt_owned(&key, &EncryptParams::Cbc { iv: vec![1; 16] }, plain, rng).is_err());
}

#[test]
fn sha256_and_gcm_above_65_mib() {
    let len = (65 << 20) + 17;
    let mut data = Vec::with_capacity(len + 16);
    let block: Vec<u8> = (0..=255).collect();
    for _ in 0..len / 256 {
        data.extend_from_slice(&block);
    }
    data.extend_from_slice(&block[..len % 256]);
    assert_eq!(
        digest_chunks(HashAlg::Sha256, data.chunks(65537)),
        hex("9351ec58b4992a096e0bd0d073fa651aee133083ca6093828c550d011269c791")
    );
    let engine = SubtleEngine::default();
    let key = aes(AesMode::Gcm, &[0; 16], 3);
    let params = EncryptParams::Gcm { iv: vec![0; 12], aad: b"large".to_vec(), tag_bits: 128 };
    let start = data.as_ptr();
    let ct = engine.encrypt_owned(&key, &params, data, rng).unwrap();
    assert_eq!(ct.as_ptr(), start);
    assert_eq!(ct.len(), len + 16);
    assert_ne!(&ct[..16], &ct[65 << 20..(65 << 20) + 16]);
    let pt = engine.decrypt_owned(&key, &params, ct, rng).unwrap();
    assert_eq!(pt.as_ptr(), start);
    assert_eq!(pt.len(), len);
    assert!(pt.chunks(256).all(|part| part == &block[..part.len()]));
}
