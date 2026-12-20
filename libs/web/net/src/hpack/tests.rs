use super::*;

fn hex(bytes: &str) -> Vec<u8> {
    bytes
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn fields(pairs: &[(&str, &str)]) -> Vec<Field> {
    pairs
        .iter()
        .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()))
        .collect()
}

#[test]
fn rfc7541_c1_integers_and_c2_representations() {
    for (number, width, encoded) in [(10, 5, "0a"), (1337, 5, "1f9a0a"), (42, 8, "2a")] {
        let mut bytes = vec![];
        write_int(&mut bytes, 0, width, number);
        assert_eq!(bytes, hex(encoded));
        let mut input = bytes.as_slice();
        assert_eq!(read_int(&mut input, width).unwrap(), number);
        assert!(input.is_empty());
    }
    let mut max = vec![];
    write_int(&mut max, 0, 7, usize::MAX);
    assert_eq!(read_int(&mut max.as_slice(), 7).unwrap(), usize::MAX);

    let blocks = [
        "400a637573746f6d2d6b65790d637573746f6d2d686561646572",
        "040c2f73616d706c652f70617468",
        "100870617373776f726406736563726574",
        "82",
    ];
    let headers = [
        ("custom-key", "custom-header"),
        (":path", "/sample/path"),
        ("password", "secret"),
        (":method", "GET"),
    ];
    for (i, (block, pair)) in blocks.iter().zip(headers).enumerate() {
        let mut decoder = Decoder::default();
        assert_eq!(
            decoder.decode(&hex(block), 1024, 1).unwrap(),
            fields(&[pair])
        );
        assert_eq!(decoder.table.size, if i == 0 { 55 } else { 0 });
    }
}

#[test]
fn rfc7541_c3_c4_request_sequences() {
    let plain = [
        "828684410f7777772e6578616d706c652e636f6d",
        "828684be58086e6f2d6361636865",
        "828785bf400a637573746f6d2d6b65790c637573746f6d2d76616c7565",
    ];
    let compressed = [
        "828684418cf1e3c2e5f23a6ba0ab90f4ff",
        "828684be5886a8eb10649cbf",
        "828785bf408825a849e95ba97d7f8925a849e95bb8e8b4bf",
    ];
    let first = fields(&[
        (":method", "GET"),
        (":scheme", "http"),
        (":path", "/"),
        (":authority", "www.example.com"),
    ]);
    let mut second = first.clone();
    second.extend(fields(&[("cache-control", "no-cache")]));
    let third = fields(&[
        (":method", "GET"),
        (":scheme", "https"),
        (":path", "/index.html"),
        (":authority", "www.example.com"),
        ("custom-key", "custom-value"),
    ]);
    let expected = [first, second, third];
    for blocks in [plain, compressed] {
        let mut decoder = Decoder::default();
        for (i, block) in blocks.iter().enumerate() {
            assert_eq!(decoder.decode(&hex(block), 1024, 5).unwrap(), expected[i]);
            assert_eq!(decoder.table.size, [57, 110, 164][i]);
        }
    }
    let mut encoder = Encoder::default();
    for (fields, block) in expected.iter().zip(compressed) {
        assert_eq!(encoder.encode(fields), hex(block));
    }
}

#[test]
fn rfc7541_c5_c6_responses_with_table_eviction() {
    let plain = [
        "4803333032580770726976617465611d4d6f6e2c203231204f637420323031332032303a31333a323120474d546e1768747470733a2f2f7777772e6578616d706c652e636f6d",
        "4803333037c1c0bf",
        "88c1611d4d6f6e2c203231204f637420323031332032303a31333a323220474d54c05a04677a69707738666f6f3d4153444a4b48514b425a584f5157454f50495541585157454f49553b206d61782d6167653d333630303b2076657273696f6e3d31",
    ];
    let compressed = [
        "488264025885aec3771a4b6196d07abe941054d444a8200595040b8166e082a62d1bff6e919d29ad171863c78f0b97c8e9ae82ae43d3",
        "4883640effc1c0bf",
        "88c16196d07abe941054d444a8200595040b8166e084a62d1bffc05a839bd9ab77ad94e7821dd7f2e6c7b335dfdfcd5b3960d5af27087f3672c1ab270fb5291f9587316065c003ed4ee5b1063d5007",
    ];
    let first = fields(&[
        (":status", "302"),
        ("cache-control", "private"),
        ("date", "Mon, 21 Oct 2013 20:13:21 GMT"),
        ("location", "https://www.example.com"),
    ]);
    let mut second = first.clone();
    second[0].1 = b"307".to_vec();
    let mut third = second.clone();
    third[0].1 = b"200".to_vec();
    third[2].1 = b"Mon, 21 Oct 2013 20:13:22 GMT".to_vec();
    third.extend(fields(&[
        ("content-encoding", "gzip"),
        (
            "set-cookie",
            "foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1",
        ),
    ]));
    let expected = [first, second, third];
    for blocks in [plain, compressed] {
        let mut decoder = Decoder::default();
        decoder.table.resize(256);
        for (i, block) in blocks.iter().enumerate() {
            assert_eq!(
                decoder.decode(&hex(block), 1024, 6).unwrap(),
                expected[i],
                "response {i}"
            );
            assert_eq!(decoder.table.size, [222, 222, 215][i]);
        }
    }
}

#[test]
fn all_huffman_symbols_and_invalid_encodings() {
    let bytes: Vec<u8> = (0..=255).collect();
    let mut compressed = vec![];
    huffman::encode(&bytes, &mut compressed);
    assert_eq!(compressed.len(), huffman::encoded_len(&bytes));
    assert_eq!(huffman::decode(&compressed, 256).unwrap(), Some(bytes));
    assert_eq!(huffman::decode(&compressed, 255).unwrap(), None);
    for invalid in ["ffffffff", "ff", "00", "1e"] {
        assert!(huffman::decode(&hex(invalid), 0).is_err(), "{invalid}");
    }
    for invalid in [
        "80",
        "be",
        "ff",
        "4002",
        "820020",
        "823f00",
        "2120",
        "202122",
        "3fe21f",
        "ff808080808080808080807f",
    ] {
        assert!(
            Decoder::default().decode(&hex(invalid), 1024, 8).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn resize_sensitive_fields_and_list_limits_preserve_connection_context() {
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();
    let pair = fields(&[("x-name", "value")]);
    let block = encoder.encode(&pair);
    assert!(matches!(
        decoder.decode(&block, 42, 1),
        Err(NetError::HeadersTooLarge)
    ));
    assert_eq!(encoder.encode(&pair), [0xbe]);
    assert_eq!(decoder.decode(&[0xbe], 43, 1).unwrap(), pair);

    encoder.set_max_size(0);
    encoder.set_max_size(128);
    let next = encoder.encode(&pair);
    assert_eq!(&next[..3], &[0x20, 0x3f, 0x61]);
    assert_eq!(decoder.decode(&next, 43, 1).unwrap(), pair);
    for pair in [
        ("cookie", ""),
        ("authorization", "token"),
        ("proxy-authorization", "token"),
        ("set-cookie", "key=value"),
    ] {
        let fields = fields(&[pair]);
        let encoded = encoder.encode(&fields);
        assert_eq!(encoded[0] & 0xf0, 0x10, "sensitive field");
        assert_eq!(decoder.decode(&encoded, 1024, 1).unwrap(), fields);
    }
    let tail = fields(&[("x-a", "one"), ("x-b", "two")]);
    assert!(matches!(
        decoder.decode(&encoder.encode(&tail), 1024, 1),
        Err(NetError::HeadersTooLarge)
    ));
    assert_eq!(decoder.decode(&[0xbe], 1024, 1).unwrap(), tail[1..]);

    // Even a literal too large to retain anywhere empties the decoder table.
    let mut oversized = vec![0x40, 0x01, b'x'];
    write_string(&mut oversized, &[0; 128]);
    assert!(matches!(
        decoder.decode(&oversized, 42, 1),
        Err(NetError::HeadersTooLarge)
    ));
    assert_eq!(decoder.table.size, 0);
}

#[test]
fn hpack_decoder_accepts_64k_table_resize_when_advertised() {
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::with_max_capacity(MAX_TABLE_SIZE);
    assert_eq!(decoder.table.capacity, INITIAL_TABLE_SIZE);
    encoder.set_max_size(MAX_TABLE_SIZE);
    let fields = vec![(b"large".to_vec(), vec![b'x'; 5000])];
    let first = encoder.encode(&fields);
    let mut input = first.as_slice();
    assert_eq!(input[0] & 0xe0, 0x20);
    assert_eq!(read_int(&mut input, 5).unwrap(), MAX_TABLE_SIZE);
    assert!(matches!(Decoder::default().decode(&first, 6000, 1), Err(NetError::InvalidHttp(_))));
    assert_eq!(decoder.decode(&first, 6000, 1).unwrap(), fields);
    let indexed = encoder.encode(&fields);
    assert_eq!(indexed, [0xbe]);
    assert_eq!(decoder.decode(&indexed, 6000, 1).unwrap(), fields);
    let mut too_large = Vec::new();
    write_int(&mut too_large, 0x20, 5, MAX_TABLE_SIZE + 1);
    assert!(matches!(decoder.decode(&too_large, 6000, 1), Err(NetError::InvalidHttp(_))));
}

/// The first three header blocks of a Chrome 158 connection: a navigation, then two equal fetches
/// with credentials.
#[test]
fn chromium_encoder_reproduces_captured_blocks() {
    let mut encoder = Encoder::default();
    encoder.chromium = true;
    let mut decoder = Decoder::default();
    for (block, cookies) in [
        ("82418c1afe0d615749509b8f34d33f878440874148b1275ad1ffb8fe6f4f61e935b4ff3f7de0fe42dbdfcfd29fce93a57858\
         bb60ea93f9fbef07f226bf9fa53f9c473cd4154bd3d87a4bfcfdf783f90b6f7f3f408b4148b1275ad1ad49e33505023f3040\
         8d4148b1275ad1ad5d034ca7b29f07226d61634f53224092b6b9ac1c8558d520a4b6c2ad617b5a54251f01317aded07f66a2\
         81b0dae053fad0321aa49d13fda992a49685340c8a6adca7e28104416e277fb521aeba0bc8b1e632586d975765c53facd8f7\
         e8cff4a506ea5531149d4ffda98ca39282a117a7b0f49580b6f2e05c0b814dc394761986d975765c53ec497ca589d34d1f43\
         aeba0c41a4c7a98f33a69a3fdf9a68fa1d75d0620d263d4c79a68fbed00177fe8d48e62b1d3cd1f46a4731581f734bf46a47\
         3158f058ebfa352398ac0ebaa6faf963e7efb4005defa1d75d0620d263d4c20d35459162f924e3aa62fdf782367efb4005dd\
         408a4148b4a549275906497f83a8f517408a4148b4a549275a93c85f86a87dcd30d25f408a4148b4a549275ad416cf023f31\
         408a4148b4a549275a42a13f8690e4b692d49f50929bd9abfa5242cb40d25fa523b3e94f684c9f518b2d4b70ddf45abefb40\
         05df4086aec31ec327d785b6007d286f", 0),
        ("82cb8704022f78c85786ba51d85b14f3c7cbca53032a2f2a7f078840e92ac7b0d31aaf7f078321ec477f06842d35a7d77392\
         9d29ad1718606bf835855d25426e3cd34cb1c6c5608441a4803f60884ce5a4b0483b3aff7f0785b600fd286f", 2),
        ("82d48704022f78d1c6cfd3d2c5c4c3c2c1c9c8c0bfbe", 2),
    ] {
        let block = hex(block);
        let fields = decoder.decode(&block, 65_536, 64).unwrap();
        assert_eq!(fields.iter().filter(|(name, _)| name == b"cookie").count(), cookies);
        assert_eq!(encoder.encode(&fields), block);
    }
}
