
#[allow(non_upper_case_globals)]
pub const kBrotliDictionaryOffsetsByLength: [u32; 25] =
  [0, 0, 0, 0, 0, 4096, 9216, 21504, 35840, 44032, 53248, 63488, 74752, 87040, 93696, 100864,
   104704, 106752, 108928, 113536, 115968, 118528, 119872, 121280, 122016];

#[allow(non_upper_case_globals)]
pub const kBrotliDictionarySizeBitsByLength: [u8; 25] =
  [0, 0, 0, 0, 10, 10, 11, 11, 10, 10, 10, 10, 10, 9, 9, 8, 7, 7, 8, 7, 7, 6, 6, 5, 5];

#[allow(non_upper_case_globals)]
pub const kBrotliMinDictionaryWordLength: u8 = 4;

#[allow(non_upper_case_globals)]
pub const kBrotliMaxDictionaryWordLength: u8 = 24;

#[allow(non_upper_case_globals)]
pub static kBrotliDictionary: [u8; 122784] = *include_bytes!("dictionary.bin");
