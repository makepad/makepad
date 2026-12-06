pub static kInvalidMatch: u32 = 0x0fff_ffff;

pub static kDictNumBits: i32 = 15;

pub static kDictHashMul32: u32 = 0x1e35_a7bd;

static STATIC_DICTIONARY_BUCKETS_LE: &[u8; 32768 * 2] = include_bytes!("static_dict_buckets.bin");
static STATIC_DICTIONARY_WORDS_LE: &[u8; 31705 * 4] = include_bytes!("static_dict_words.bin");

#[derive(Clone, Copy)]
#[repr(C)]
pub struct DictWord {
    pub l: u8,
    pub t: u8,
    pub i: u16,
}
impl DictWord {
    #[inline(always)]
    pub fn len(self) -> u8 {
        self.l
    }
    #[inline(always)]
    pub fn transform(self) -> u8 {
        self.t
    }
    #[inline(always)]
    pub fn idx(self) -> u16 {
        self.i
    }
}

#[inline(always)]
pub fn static_dict_bucket(idx: usize) -> u16 {
    assert!(idx < STATIC_DICTIONARY_BUCKETS_LE.len() / 2);
    let start = idx * 2;
    u16::from_le_bytes([
        STATIC_DICTIONARY_BUCKETS_LE[start],
        STATIC_DICTIONARY_BUCKETS_LE[start + 1],
    ])
}

#[inline(always)]
pub fn static_dict_word(offset: usize) -> DictWord {
    assert!(offset < STATIC_DICTIONARY_WORDS_LE.len() / 4);
    let start = offset * 4;
    DictWord {
        l: STATIC_DICTIONARY_WORDS_LE[start],
        t: STATIC_DICTIONARY_WORDS_LE[start + 1],
        i: u16::from_le_bytes([
            STATIC_DICTIONARY_WORDS_LE[start + 2],
            STATIC_DICTIONARY_WORDS_LE[start + 3],
        ]),
    }
}
