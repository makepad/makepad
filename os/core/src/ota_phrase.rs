//! The device's OTA key as a person handles it: six common words, or the 64 hex digits of a raw
//! key. Either text names one 32-byte key, the same on the device, in its boot arguments and in
//! the host tools. Nothing here allocates, and no `Debug` output shows a key.
#![forbid(unsafe_code)]

use crate::{
    arm64::parse_hex32,
    hal::HalError,
    kdf::pbkdf2_hmac_sha256,
    store::{BlockDevice, Store},
};
use core::fmt;

/// Where a device keeps its key: the first place that holds one counts.
pub const OTA_KEY_PATHS: [&[u8]; 2] = [b"/etc/ota.key", b"/secrets/ota.key"];
/// The longest key file read: the text and the white space an editor may leave around it.
pub const OTA_KEY_FILE_MAX: usize = 128;

const PHRASE_WORDS: usize = 6;
const WORD_BITS: usize = 11;
const WORD_COUNT: usize = 1 << WORD_BITS;
const PHRASE_SALT: &[u8] = b"MKP-OTA-PHRASE-V1";
/// Six words are 66 random bits. The rounds make each guess at a recorded request cost more.
const PHRASE_ROUNDS: u32 = 200_000;

/// A valid key in its canonical text: `word-word-word-word-word-word`, or 64 lowercase hex
/// digits. It has no white space, so it fits a boot argument.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct OtaKeyText {
    text: [u8; 64],
    len: u8,
}

impl fmt::Debug for OtaKeyText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl OtaKeyText {
    const EMPTY: Self = Self { text: [0; 64], len: 0 };

    /// Six words of at most 8 letters and their hyphens take 53 bytes.
    fn push(&mut self, bytes: &[u8]) {
        let at = usize::from(self.len);
        self.text[at..at + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len() as u8;
    }

    fn push_word(&mut self, word: &str) {
        if self.len != 0 { self.push(b"-"); }
        self.push(word.as_bytes());
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.text[..usize::from(self.len)]).unwrap_or("")
    }

    /// The 32-byte key. A phrase takes [`derive_ota_phrase_key`]'s time: keep the result.
    pub fn key(&self) -> [u8; 32] {
        parse_hex32(self.as_str()).unwrap_or_else(|| derive_ota_phrase_key(self.as_str()))
    }
}

fn word(index: usize) -> &'static str {
    WORDS.split_ascii_whitespace().nth(index).expect("the list has a word for every index")
}

/// The phrase that 66 bits of `random` select, each word equally likely.
pub fn generate_ota_phrase(random: &[u8; 16]) -> OtaKeyText {
    let bits = u128::from_le_bytes(*random);
    let mut phrase = OtaKeyText::EMPTY;
    for i in 0..PHRASE_WORDS {
        phrase.push_word(word((bits >> (i * WORD_BITS)) as usize % WORD_COUNT));
    }
    phrase
}

/// Six listed words in any case, separated by white space, hyphens or underscores.
pub fn normalize_ota_phrase(input: &str) -> Option<OtaKeyText> {
    let mut phrase = OtaKeyText::EMPTY;
    let mut count = 0;
    for typed in input.split(|c: char| c.is_ascii_whitespace() || c == '-' || c == '_').filter(|w| !w.is_empty()) {
        count += 1;
        if count > PHRASE_WORDS { return None; }
        phrase.push_word(WORDS.split_ascii_whitespace().find(|w| w.eq_ignore_ascii_case(typed))?);
    }
    (count == PHRASE_WORDS).then_some(phrase)
}

/// PBKDF2-HMAC-SHA256 over the canonical phrase.
pub fn derive_ota_phrase_key(canonical_phrase: &str) -> [u8; 32] {
    let mut key = [0; 32];
    pbkdf2_hmac_sha256(canonical_phrase.as_bytes(), PHRASE_SALT, PHRASE_ROUNDS, &mut key);
    key
}

/// The canonical text of a key someone typed, or `None` when it is neither form.
pub fn canonicalize_ota_key_text(text: &str) -> Option<OtaKeyText> {
    let text = text.trim_ascii();
    if parse_hex32(text).is_none() { return normalize_ota_phrase(text); }
    let mut hex = OtaKeyText::EMPTY;
    hex.push(text.as_bytes());
    hex.text.make_ascii_lowercase();
    Some(hex)
}

pub fn is_valid_ota_key_text(text: &str) -> bool {
    canonicalize_ota_key_text(text).is_some()
}

/// The key either text form names.
pub fn parse_ota_key(text: &str) -> Option<[u8; 32]> {
    canonicalize_ota_key_text(text).map(|text| text.key())
}

/// What a device's store says of its key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoredOtaKey {
    Absent,
    /// A key file is there, or may be, but gives no key. It is never replaced unasked.
    Unusable,
    Key(OtaKeyText),
}

pub fn read_stored_ota_key<D: BlockDevice>(s: &mut Store<'_, D>) -> StoredOtaKey {
    let mut found = StoredOtaKey::Absent;
    for path in OTA_KEY_PATHS {
        let mut file = [0; OTA_KEY_FILE_MAX];
        let text = match s.get_kv(path, &mut file) {
            Ok(n) => core::str::from_utf8(&file[..n]).ok().and_then(canonicalize_ota_key_text),
            Err(HalError::NotFound) => continue,
            Err(_) => None,
        };
        match text {
            Some(text) => return StoredOtaKey::Key(text),
            None => found = StoredOtaKey::Unusable,
        }
    }
    found
}

/// 2048 common words in order, written for this list: 3 to 8 letters, without sound-alikes. A
/// word's position is its 11 bits, so the list never changes.
const WORDS: &str = "
abacus ability above absorb acorn acrobat active actor adapt admiral adobe advice afford agenda agile airport
airship album alcove algebra alley almanac almond alpaca alpine amuse anchor animal ankle annual answer
antenna antler anvil apple apricot apron aquatic arcade archer arctic arena armor aroma arrive arrow artist
ascend ashore aspen asphalt atlas atom attic auburn august author autumn avenue avocado awake award awning
axis axle azure backpack bacon badger bagel bakery balance balcony ballad balloon bamboo banana bandage banjo
banner barley barn barrel basin basket bathtub battery bayou beacon beagle beaker beam beard become bedrock
beehive beetle begin belfry believe belong bench beside beyond bicycle bingo birch biscuit bishop bison
blanket blaze blender blimp blizzard blossom blouse blue bluff blunt bobcat boiler bonfire bonnet bonus book
border borrow botany bottle boulder bounce bouquet bowtie boxcar bracket braid branch brass brave breeze
bridge brief bright brisk broad broccoli bronze broom brush bubble bucket buckle buffalo buggy bugle builder
bulb bumper bundle bungalow bunny burger burlap burrow bushel busy butler button buzzard cabbage cabin cactus
cadet cafe calcium calendar camel camera canal canary candle canoe canopy canteen canvas canyon capable
captain caramel caravan carbon cardinal cargo carnival carpet carrot carton cartoon cascade cashew casino
castle casual catalog catcher cavern cedar ceiling celery cello cement center century ceramic certain chair
chalk champion channel chapel chapter charcoal chariot chart chase cheddar cheerful cheese chef cherry chess
chestnut chicken chief chimney chipmunk chisel chorus chrome chuckle cider cinema cinnamon circle circuit
circus citizen citrus city clarinet classic clay clean clever cliff climate climb clinic cloak closet cloud
clover cluster cobalt cobra cocoa coconut coffee collar color comet comfort comic common compass compost
concert condor confetti conjure consider contact cookie copper coral cork corner cosmic costume cottage cotton
couch cougar country courage cousin coyote cozy crab cradle craft crane crater crayon create credit crescent
cricket crimson crisp crocus crown cruise crumb crunch crystal cube cuckoo cucumber culture cumin cupboard
cupcake curious curly current curtain curve cushion custard custom cycle cyclone cypress dahlia daisy dancer
dapper daring darling dash daylight dazzle debut decade decimal deck decorate deer delight deliver delta denim
dentist deposit depot deputy design detail develop dewdrop diagram dial diamond diary diesel digital dinghy
dinner dinosaur diploma direct discover display distant dizzy doctor dogwood dolphin domain domino donkey
donut doorbell doorway dormouse double dove downhill dragon drama drawer dream dress drift drill drizzle drum
drummer dryer duchess duckling dugout dumpling duplex durable dusk dusty dutiful dwarf dynamo eager eagle
early earmuff earnest earth easel easy echo eclair eclipse ecology edge edition educate eggplant eggshell
eight elastic elbow elder electric elegant element elephant elevator eleven elm ember emblem embrace emerald
emperor enable enamel encore endless engine enjoy enough entire entrance envelope epic equal equator eraser
errand escape espresso essay estate evening event everyday evolve exact example excite exhibit exotic expand
expert explain explore express extra eyebrow eyelash fabric factory faculty falcon family famous fancy fanfare
farmer fashion faucet favor feline fence fern festival field fiesta fifteen fig figure filter final finch
finish firefly fireside firm first fisher fjord flagpole flamingo flannel flash flavor fleet flicker flight
flint float flock floor floral fluffy flute flyer foam focus foggy foil folder follow fondue football footpath
forest forever forge formal formula fortune forward fossil fountain fox fragment frame freckle freedom freight
frequent fresco fresh friday friend frigate fringe frisbee frog frontier frosty frozen fruit fudge fulcrum
funnel furnace furry future fuzzy gadget galaxy gallery gallon gallop garage garden gardener gargoyle garland
garlic garment garnet gate gather gazebo gazelle gecko gelatin gemstone general generous genius gentle genuine
geology gerbil geyser giant giddy ginger giraffe glacier glad glade glass gleam glimmer glitter globe glossy
gnome goat goblet goblin goggles golden goldfish gondola goose gopher gorgeous gorilla gourmet graceful
gradual graffiti grammar grand granite granola graph gravel gravity gravy green greeting griddle grocery
groove grotto ground group grove growth guard guava guess guide guitar gulf gumdrop guppy gutter gymnast habit
hacksaw haiku hairpin halfway halibut hallway halo hamlet hammer hammock hamster handbag handmade handsome
handy hangar happen happy harbor harmony harness harp harvest hatbox hawk hazel hazelnut headline heart hearth
heather heaven hedge hedgehog height helium helmet helper herald herb heritage hermit heron hexagon hickory
hidden highland highway hiker hilltop history hockey holiday hollow home honest honor hoodie hopeful horizon
hornet horse hospital hostel hourly hover hummus humor hundred hungry hurdle hurray husky hydrant hyena
iceberg icicle idea identity igloo iguana imagine impress improve inch include income indigo indoor industry
infinite inform inkwell inland inlet input insect inside inspire install instinct intend invent invite iris
iron island isotope ivory ivy jackal jacket jaguar jamboree january jasmine javelin jaybird jazz jester jewel
jigsaw jingle jockey jogger join joke jolly journal journey joyful juggle juice july jumble jumbo jump
junction june junior juniper jupiter kale kangaroo karate kayak kebab keel keepsake kelp kennel kernel
kerosene keyboard keyhole kick kidney kilogram kimono kindle kindness kingdom kiosk kitchen kite kitten kiwi
knapsack kneecap knitting knob knuckle koala kumquat label labor ladder ladle ladybug lagoon lake lamp lantern
laptop large lark lasso latitude lattice laugh laundry laurel lava lavender lawn lawyer layer leader leaflet
league learn leather lecture leeway legend lemon lemonade lemur lend lentil leopard letter lettuce lever
liberty library lichen lifeboat lighten likely lilac lily lime limit linden linen lion liquid listen little
lively lizard llama loaf lobby lobster locker lodge lofty logic lollipop lookout loom lotion lotus lounge
lucky luggage lullaby lumber lunar lunch lupine lyric macaw machine magenta magic magma magnet magnolia magpie
mahogany mailbox mallard mammoth manager mandarin mansion manual maple marathon marble margin marigold marina
marker market marlin marmot marsh martian marvel mascot mason master matinee matrix mattress mayor meadow
measure medical medium medley mellow melody melon member memory mentor menu mercury mermaid merry message
meteor method metro micro midday middle midnight mighty millet million mimosa mineral minnow mint minute
miracle mirror mischief mission mitten mixer mobile mocha modern modest module molasses moment monarch monday
money mongoose monitor monkey monsoon month monument moon moonbeam morning mosaic moss motel mother motion
mountain mouse movie muffin mulberry mule multiply museum mushroom music musical muskrat mustache mustang
mustard muzzle mystery mythical nacho napkin narrate narrow narwhal nation native natural nature nautical navy
nearby nebula necklace nectar needle neighbor neon nephew neptune nettle network neutral newborn newly newt
nibble nickel nifty nightcap nimble nitrogen noble nocturne nomad noodle normal north notable notebook notice
nougat novel november nozzle nuance nucleus nugget number numeric nursery nutmeg nylon oak oasis oatmeal
obelisk object oboe observe obtain obvious ocean ocelot octagon octave october octopus odyssey offer office
often olive omega omelet online onyx opera operate opinion optic option orange orbit orchard orchid order
oregano organ organic origami original oriole ornament osprey ostrich otter outback outdoor outfit outline
outpost oval oven overall overcoat overlook owl oxygen oyster paddock padlock pagoda painter pajamas palace
palette palm pancake panda panel panorama pansy panther papaya paper paprika parade paradise paragon parasol
parcel parent parka parking parrot parsley parsnip partner party passage passport pasta pastel pastry pasture
patch patient patio patriot patrol pattern pavement pavilion peach peacock peanut pearl pebble pecan pelican
pencil penguin pennant pepper perfect perform perfume perhaps person petal petunia pewter phantom pheasant
phone photo phrase physics piano piccolo pickle picnic picture pigeon pilgrim pillar pillow pilot pinball pink
pinwheel pioneer pipeline pirate pitcher pixel pizza placard planet plant plaster plastic plateau platform
platinum platter playful plaza pleasant plenty plow plum plumber plume plush pluto plywood pocket podium poem
poetry polar polenta polite polka polygon pontoon pony poodle popcorn poplar poppy popular porridge portable
portrait position positive possible postcard poster potato pottery poultry powder practice prairie praise
prefer premium prepare present pretzel primary prince print prism private prize process produce profile
program project promise prompt proper protect proton proud provide prune public pudding puddle puffin pulley
pulp pulsar pumpkin punctual pupil puppet purple purpose puzzle pyramid python quail quaint quality quantity
quarry quarter quartz quasar queen query quest question quiche quick quiet quill quinoa quintet quiver quiz
quote rabbit raccoon racket radar radiant radiator radio radish raffle rafter ragtime railroad railway rainbow
raincoat raisin rally ramble ranch ranger rapid rapport rattle raven ravine ravioli reader ready realm reason
rebuild recall receive recipe record recover recycle reef referee refine reflect refresh regal regatta region
regular reindeer relate relay relief relish remain remedy remember remote renew repair repeat reply rescue
research resident resort respect respond result retail return reunion reveal review reward rhubarb rhythm
ribbon rice riddle ridge rigid ripple river riverbed roadside roast robin robot robust rocky rodeo romance
roof rookie rooster rosebud rosemary rosy rotate rotor rotunda rowboat royal rubber ruby rucksack rudder rugby
ruler runner runway rural russet rustic rye saddle safari saffron sage sailboat sailor salad salmon salsa
salute salvage sample sandal sandbox sandwich sapling sapphire sardine satchel satin saturn saucer sauna
sausage savanna savory sawdust scallop scarf scarlet scenic schedule scholar school schooner science scissors
scooter scout screen scribble script scroll scuba sculptor seafood seagull seahorse seal search season seaweed
second secret section seesaw segment select senior sensible sentence sentry sequoia serenade series serious
service sesame settle seven shadow shallow shampoo shamrock shape sheep shell shelter shepherd sherbet sheriff
shield shimmer shine ship shoebox shoelace shovel shower shrimp shrub shuffle shutter shuttle sidewalk siesta
sigma signal silent silk silly silver similar simple singer siren sister sixteen skating sketch skillet
skipper skunk skylark skyline slalom sleeve slender slice slipper slogan slope sloth small smart smile smoke
smooth snack snail snapshot sneaker snorkel snow snowball snowfall snowman snug soapbox soccer social socket
sofa softball solid soloist solution someday sonar sonata song soprano sorbet sound soup source south souvenir
soybean space spaniel spark sparkle sparrow spatula speaker special spectrum speech speedy sphere spinach
spindle spiral spirit splash splendid sponge spoon sport spring sprinkle sprout spruce spyglass square squash
squid squirrel stable stadium stallion standard stapler starch starfish starling startup station statue steady
steam steeple stellar stencil stereo stew stick stilt stirrup stitch stocking stool storage story stove
strategy straw stream street stretch strong student studio sturdy stylish subject subway success suds sugar
suitable suitcase summer summit sunbeam sunburst sundial sunfish sunlight sunrise sunset superb supper supply
support supreme surf surface surprise survey sushi suspend swallow swamp swan sweater sweet swift swim swing
swirl switch symphony syrup system table tablet taco tactic tadpole taffeta taffy tailor talent tandem tangelo
tangent tango tanker tapestry tapioca tapir target tavern taxi teacher teacup teak teammate teapot teaspoon
technic teddy telegram tempo tenant tender tennis tenor tent terrace terrain terrific textile texture thankful
theater theme theory thermal thicket thimble thirteen thirty thistle thorough thousand thread thrifty thrive
throne thunder thursday ticket tiger timber timid tinker tinsel tiny tiptoe tissue title toaster toboggan
today toddler toffee together tomato tomorrow toolbox topaz topic topsoil torch tornado tortoise toucan tough
tourist toward tower town tractor trade traffic trailer train transfer transit trapeze travel treasure treaty
tree treetop trellis trend triangle tribute tricycle trident trifle trillium trilogy trio triple triumph
trolley trombone trophy tropical trout trowel truffle truly trumpet trunk tugboat tulip tumble tuna tundra
tunnel turbine turkey turmeric turnip turtle tutor tuxedo twelve twenty twilight twin twist typical ukulele
umbrella umpire uncle uncover under undergo uniform union unique unison unit universe unlock unpack untie
unusual unveil unwind update upgrade uphill uplift upper upright upstairs uptown upward uranium urban useful
usher usual utensil utopia vacation vaccine valiant valid valley valve vanilla vantage vapor variety various
varnish vault vector vegan velcro velvet vendor veranda verbal verdict verify vermouth version vertical vessel
veteran viaduct vibrant video village vine vineyard vintage vinyl viola violet violin virtual virtue visible
vision visit visitor visual vitamin vivid vocal voice volcano volley voltage volume voter vowel voyage vulture
waffle wagon waiter walkway wallaby wallet walnut walrus waltz wander warbler wardrobe warm warranty washer
water wave waxwing wealth weaver website wedding weekday weekend welcome welder western wetland wharf wheat
wheel whimsy whisk whisper whistle white widget width wigwam wild willow windmill window windy winery wing
winter wisdom wisely wishbone wishful wisteria witty wizard wolf wombat woodland woodwind woolen word workshop
world worthy wren wrench wrinkle wrist writer yacht yardage yearbook yeast yellow yodel yoga yogurt yonder
young younger youthful yucca yuletide zany zebra zenith zephyr zeppelin zero zesty zigzag zinc zipper zircon
zodiac zone zoology zucchini
";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{workspace_len, STORE_BLOCK_SIZE, STORE_MIN_BLOCKS};
    use std::{collections::HashSet, format, string::String, vec, vec::Vec};

    /// The words at positions 0, 1, 2, 3, 2046 and 2047.
    const PHRASE: &str = "abacus-ability-above-absorb-zoology-zucchini";

    #[test]
    fn the_word_list_is_whole_sorted_and_plain() {
        let words: Vec<_> = WORDS.split_ascii_whitespace().collect();
        assert_eq!(words.len(), WORD_COUNT);
        assert!(words.windows(2).all(|w| w[0] < w[1]), "sorted, so no word is there twice");
        assert!(words.iter().all(|w| (3..=8).contains(&w.len()) && w.bytes().all(|b| b.is_ascii_lowercase())));
    }

    #[test]
    fn phrases_take_eleven_bits_a_word() {
        let bits = [0u128, 1, 2, 3, 2046, 2047].iter().enumerate().fold(0, |bits, (i, w)| bits | w << (11 * i));
        assert_eq!(generate_ota_phrase(&bits.to_le_bytes()).as_str(), PHRASE);
        assert_eq!(generate_ota_phrase(&(bits | u128::MAX << 66).to_le_bytes()).as_str(), PHRASE, "the other bits are unused");
        // Every index names its own word at every place of the phrase.
        for place in 0..PHRASE_WORDS {
            let seen: HashSet<String> = (0..WORD_COUNT as u128).step_by(31).map(|w| {
                let phrase = generate_ota_phrase(&(w << (11 * place)).to_le_bytes());
                assert_eq!(normalize_ota_phrase(phrase.as_str()), Some(phrase));
                phrase.as_str().split('-').nth(place).unwrap().into()
            }).collect();
            assert_eq!(seen.len(), WORD_COUNT.div_ceil(31));
        }
    }

    #[test]
    fn typed_phrases_reach_one_canonical_text() {
        for typed in [PHRASE, "  Abacus ability ABOVE\tabsorb  zoology zucchini\n", "abacus_ability-above - absorb zoology--zucchini"] {
            assert_eq!(normalize_ota_phrase(typed).unwrap().as_str(), PHRASE, "{typed:?}");
        }
        for bad in ["", "abacus", "abacus-ability-above-absorb-zoology", "abacus-ability-above-absorb-zoology-zucchini-zone",
            "abacus-ability-above-absorb-zoology-zucchinis", "abacus,ability,above,absorb,zoology,zucchini"] {
            assert!(!is_valid_ota_key_text(bad), "{bad:?}");
        }
        let hex = "aB".repeat(32);
        assert_eq!(canonicalize_ota_key_text(&format!("{hex}\n")).unwrap().as_str(), hex.to_lowercase());
        assert_eq!(parse_ota_key(&hex), Some([0xab; 32]));
        assert!(!format!("{:?}", StoredOtaKey::Key(normalize_ota_phrase(PHRASE).unwrap())).contains("abacus"));
    }

    /// The expected key comes from another PBKDF2 implementation (Python's `hashlib`).
    #[test]
    fn a_phrase_derives_the_same_key_everywhere() {
        let start = std::time::Instant::now();
        let key = parse_ota_key("ABACUS ability above absorb zoology zucchini").unwrap();
        std::println!("derived in {:?}", start.elapsed());
        assert_eq!(key, parse_hex32("f5f83460af87604fa050473bd758b0d87921957fb8a2edac975fae695bc6c39c").unwrap());
    }

    struct Disk(Vec<u8>);

    impl BlockDevice for Disk {
        fn block_count(&self) -> u64 { (self.0.len() / STORE_BLOCK_SIZE) as u64 }
        fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
            buf.copy_from_slice(&self.0[start as usize * STORE_BLOCK_SIZE..][..buf.len()]);
            Ok(())
        }
        fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
            self.0[start as usize * STORE_BLOCK_SIZE..][..buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&mut self) -> Result<(), HalError> { Ok(()) }
    }

    #[test]
    fn the_stored_key_is_the_first_readable_file() {
        let mut ws = vec![0; workspace_len(STORE_MIN_BLOCKS)];
        let mut s = Store::format(Disk(vec![0; STORE_MIN_BLOCKS as usize * STORE_BLOCK_SIZE]), &mut ws).unwrap();
        assert_eq!(read_stored_ota_key(&mut s), StoredOtaKey::Absent);
        s.put_kv(OTA_KEY_PATHS[0], b"not a key").unwrap();
        assert_eq!(read_stored_ota_key(&mut s), StoredOtaKey::Unusable);
        s.put_kv(OTA_KEY_PATHS[0], &[b'a'; OTA_KEY_FILE_MAX + 1]).unwrap();
        assert_eq!(read_stored_ota_key(&mut s), StoredOtaKey::Unusable);
        s.put_kv(OTA_KEY_PATHS[1], "5a".repeat(32).as_bytes()).unwrap();
        assert!(matches!(read_stored_ota_key(&mut s), StoredOtaKey::Key(k) if k.key() == [0x5a; 32]));
        s.put_kv(OTA_KEY_PATHS[0], format!("{PHRASE}\n").as_bytes()).unwrap();
        assert!(matches!(read_stored_ota_key(&mut s), StoredOtaKey::Key(k) if k.as_str() == PHRASE));
    }
}
