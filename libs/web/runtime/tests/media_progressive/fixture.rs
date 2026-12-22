//! An indexed movie with a real stereo pulse and intra PCM H.264 pictures.

/// One AAC-LC channel pair, with the same spectral pulse on both sides. Four
/// steps of global gain double the amplitude, so channel order is observable.
pub fn access_unit() -> Vec<u8> {
    let mut packet = Vec::new();
    let mut bit = 0;
    let mut field = |width: u8, value: u8| {
        for i in (0..width).rev() {
            if bit == 0 { packet.push(0); }
            *packet.last_mut().unwrap() |= ((value >> i) & 1) << (7 - bit);
            bit = (bit + 1) % 8;
        }
    };
    field(3, 1); // ID_CPE
    field(4, 0); // tag
    field(1, 1); // common window
    field(4, 0); // reserved, only long sequence, sine window
    field(6, 1); // one scalefactor band
    field(3, 0); // no prediction or mid/side coding
    for gain in [170, 166] {
        field(8, gain);
        field(4, 1); // spectral codebook 1
        field(5, 1); // section covers one band
        field(1, 0); // scalefactor delta 0
        field(1, 1); // pulse data
        field(8, 0); // one pulse, starting in band 0
        field(5, 2); // spectral line
        field(4, 8); // pulse amplitude
        field(2, 0); // no TNS or gain control
        field(1, 0); // spectral tuple (0, 0, 0, 0) before the pulse
    }
    field(3, 7); // ID_END, zero padded to a byte
    packet
}

pub fn words(fields: &[u32]) -> Vec<u8> {
    fields.iter().flat_map(|x| x.to_be_bytes()).collect()
}

pub fn atom(kind: &[u8; 4], parts: &[Vec<u8>]) -> Vec<u8> {
    let body = parts.concat();
    [words(&[body.len() as u32 + 8]), kind.to_vec(), body].concat()
}

/// A baseline, all-IDR 64x64 image. Each of the 16 I_PCM macroblocks
/// contains 256 luma samples and two 8x8 subsampled chroma planes.
pub fn picture() -> Vec<u8> {
    let mut slice = vec![0x65, 0xb8, 0x48, 0x68];
    for i in 0..16 {
        if i != 0 { slice.extend([0x0d, 0]); }
        slice.extend([64; 256]);
        slice.extend([128; 128]);
    }
    slice.push(0x80);
    [words(&[slice.len() as u32]), slice].concat()
}

/// Two AAC access units per image and one chunk of each per interleave.
/// A tail moov requires jumping over mdat to read the sample tables.
pub fn indexed_mp4(pictures: u32) -> Vec<u8> {
    const RATE: u32 = 48_000;
    let duration = 2048 * pictures;
    let matrix = words(&[1 << 16, 0, 0, 0, 1 << 16, 0, 0, 0, 1 << 30]);
    let mut file = atom(b"ftyp", &[b"iso6\0\0\0\0iso6mp41".to_vec()]);
    let audio = access_unit();
    let video = picture();
    let stride = (video.len() + 2 * audio.len()) as u32;
    let first = file.len() as u32 + 8;
    let chunk = [video.clone(), audio.clone(), audio.clone()].concat();
    file.extend(atom(b"mdat", &[chunk.repeat(pictures as usize)]));
    let track = |id, kind: &[u8; 4], entry, per, size, offset, dims| {
        let stbl = atom(b"stbl", &[
            atom(b"stsd", &[words(&[0, 1]), entry]),
            atom(b"stts", &[words(&[0, 1, pictures * per, 2048 / per])]),
            atom(b"stsc", &[words(&[0, 1, 1, per, 1])]),
            atom(b"stsz", &[words(&[0, size, pictures * per])]),
            atom(b"stco", &[words(&[0, pictures]), words(&(0..pictures).map(|i| offset + stride * i).collect::<Vec<_>>())]),
        ]);
        let tkhd = atom(b"tkhd", &[
            words(&[3, 0, 0, id, 0, duration, 0, 0, 0, if id == 2 { 1 << 24 } else { 0 }]),
            matrix.clone(), words(&[dims, dims]),
        ]);
        let mdia = atom(b"mdia", &[
            atom(b"mdhd", &[words(&[0, 0, 0, RATE, duration, 0x55c4_0000])]),
            atom(b"hdlr", &[words(&[0, 0]), kind.to_vec(), vec![0; 13]]),
            atom(b"minf", &[stbl]),
        ]);
        atom(b"trak", &[tkhd, mdia])
    };
    let mvhd = atom(b"mvhd", &[
        words(&[0, 0, 0, RATE, duration, 1 << 16, 1 << 24, 0, 0]), matrix.clone(), vec![0; 24], words(&[3]),
    ]);
    let mut visual = vec![0; 78];
    visual[7] = 1;
    visual[24..28].copy_from_slice(&[0, 64, 0, 64]);
    let avcc = atom(b"avcC", &[vec![
        1, 66, 0xc0, 31, 0xff, 0xe1, 0, 7, 0x67, 66, 0xc0, 31, 0xda, 0x10, 0x99,
        1, 0, 4, 0x68, 0xce, 0x38, 0x80,
    ]]);
    let avc = atom(b"avc1", &[visual, avcc]);
    let esds = atom(b"esds", &[
        words(&[0]), vec![3, 25, 0, 1, 0, 4, 17, 0x40, 0x15], vec![0; 11],
        vec![5, 2, 0x11, 0x90, 6, 1, 2],
    ]);
    let aac = atom(b"mp4a", &[words(&[0, 1, 0, 0, 2 << 16 | 16, 0, RATE << 16]), esds]);
    file.extend(atom(b"moov", &[
        mvhd, track(1, b"vide", avc, 1, video.len() as u32, first, 64 << 16),
        track(2, b"soun", aac, 2, audio.len() as u32, first + video.len() as u32, 0),
    ]));
    file
}
