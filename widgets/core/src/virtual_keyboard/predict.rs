//! Suggestions, corrections and next-letter gravity for the virtual keyboard: a port of the
//! Town phone keyboard's dictionary. The ranked word list is sorted once by its lowercase key,
//! so a prefix is a binary search and a scan of just the words it starts (O(log N + k)), not of
//! every word on every keystroke.

use crate::makepad_platform::ime::ImeVocabulary;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::OnceLock;

/// The rank a town member's name takes among the words.
const MENTION_RANK: u16 = 300;
/// The rank a word learned from the lines on screen takes.
const HEARD_RANK: u16 = 1500;
/// A line's word that is one slip from a word commoner than this is a typo, not learned.
const TYPO_RANK: u16 = 1000;
/// Below four letters only a correction to a word commoner than this replaces what was typed.
const SHORT_FIX_RANK: u16 = 250;

/// Contractions as thumbs type them, without the apostrophe.
const SHORT: &[(&str, &str)] = &[
    ("i", "I"), ("im", "I'm"), ("ive", "I've"), ("ill", "I'll"), ("dont", "don't"), ("doesnt", "doesn't"),
    ("didnt", "didn't"), ("cant", "can't"), ("couldnt", "couldn't"), ("wont", "won't"), ("wouldnt", "wouldn't"),
    ("shouldnt", "shouldn't"), ("isnt", "isn't"), ("arent", "aren't"), ("wasnt", "wasn't"), ("werent", "weren't"),
    ("havent", "haven't"), ("hasnt", "hasn't"), ("hadnt", "hadn't"), ("its", "it's"), ("thats", "that's"),
    ("whats", "what's"), ("theres", "there's"), ("heres", "here's"), ("wheres", "where's"), ("hows", "how's"),
    ("whos", "who's"), ("hes", "he's"), ("shes", "she's"), ("youre", "you're"), ("youve", "you've"),
    ("youll", "you'll"), ("youd", "you'd"), ("weve", "we've"), ("theyre", "they're"), ("theyve", "they've"),
    ("theyll", "they'll"), ("lets", "let's"), ("couldve", "could've"), ("wouldve", "would've"),
    ("shouldve", "should've"),
];
/// These are words too, so they are only offered, never corrected to.
const ALSO_WORDS: &[&str] = &["ill", "its", "lets", "hes", "shes"];
/// The letter keys in the order their rows are drawn, and each row's offset in keys.
const KEY_ROWS: [(&str, f64); 3] = [("qwertyuiop", 0.0), ("asdfghjkl", 0.25), ("zxcvbnm", 0.75)];

fn short(typed: &str) -> Option<&'static str> {
    SHORT.iter().find(|(k, _)| *k == typed).map(|(_, v)| *v)
}

fn also_word(typed: &str) -> bool {
    ALSO_WORDS.contains(&typed)
}

fn key_place(letter: char) -> Option<(f64, f64)> {
    KEY_ROWS.iter().enumerate().find_map(|(y, (row, offset))| {
        row.chars().position(|c| c == letter).map(|i| (i as f64 + offset, y as f64))
    })
}

/// The keys beside a letter, in the order the rows are drawn.
fn neighbors(letter: char) -> impl Iterator<Item = char> {
    let at = key_place(letter);
    KEY_ROWS.iter().flat_map(|(row, _)| row.chars()).filter(move |&other| match (at, key_place(other)) {
        (Some((ax, ay)), Some((bx, by))) => other != letter && (ax - bx).hypot(ay - by) <= 1.3,
        _ => false,
    })
}

/// Compares a word's ASCII-lowercase form with a lowercase key.
fn cmp_lower(word: &str, key: &str) -> Ordering {
    word.bytes().map(|b| b.to_ascii_lowercase()).cmp(key.bytes())
}

fn starts_with_lower(word: &str, prefix: &str) -> bool {
    word.len() >= prefix.len() && word.bytes().zip(prefix.bytes()).all(|(a, b)| a.to_ascii_lowercase() == b)
}

/// The ranked words, sorted by their lowercase key; the rank is the place in `WORDS`.
fn base_words() -> &'static [(&'static str, u16)] {
    static BASE: OnceLock<Vec<(&'static str, u16)>> = OnceLock::new();
    BASE.get_or_init(|| {
        let mut base: Vec<(&'static str, u16)> = WORDS.split(' ').enumerate().map(|(rank, w)| (w, rank as u16)).collect();
        base.sort_by(|a, b| a.0.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.0.bytes().map(|c| c.to_ascii_lowercase())));
        base
    })
}

fn is_letter_or_apostrophe(c: char) -> bool {
    c.is_alphabetic() || c == '\''
}

/// `word` in the capitals of what was typed.
fn shaped(word: &str, typed: &str, caps: bool) -> String {
    if caps || (typed.chars().count() > 1 && typed == typed.to_uppercase() && typed != typed.to_lowercase()) {
        return word.to_uppercase();
    }
    let mut typed_chars = typed.chars();
    match typed_chars.next() {
        Some(first) if first.to_lowercase().ne(std::iter::once(first)) => {
            let mut chars = word.chars();
            match chars.next() {
                Some(c) => c.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        }
        _ => word.to_string(),
    }
}

/// The words of a line as the dictionary learns them: a letter followed by at least two
/// letters or apostrophes.
fn line_words(line: &str) -> impl Iterator<Item = &str> {
    line.split(|c: char| !is_letter_or_apostrophe(c)).filter_map(|run| {
        let start = run.find(|c: char| c.is_alphabetic())?;
        let word = &run[start..];
        (word.chars().count() >= 3).then_some(word)
    })
}

/// A word the town knows: a member's name or a word from the lines on screen.
#[derive(Clone, Debug)]
struct TownWord {
    key: String,
    word: String,
    rank: u16,
}

#[derive(Clone, Copy, Debug)]
struct Entry<'a> {
    word: &'a str,
    rank: u16,
}

/// One of the best few completions, ordered by rank, then the dictionary before the town,
/// then the order they were learned in.
type Candidate<'a> = ((u16, u8, u32), &'a str);

fn keep_best<'a>(best: &mut [Option<Candidate<'a>>; 3], cand: Candidate<'a>) {
    let mut cand = Some(cand);
    for slot in best.iter_mut() {
        match (slot.as_ref(), cand.as_ref()) {
            (None, _) => {
                *slot = cand.take();
                return;
            }
            (Some(s), Some(c)) if c.0 < s.0 => std::mem::swap(slot, &mut cand),
            _ => {}
        }
    }
}

pub struct Predictor {
    /// The ranked words, sorted by lowercase key for O(log N) prefix lookup.
    base: &'static [(&'static str, u16)],
    /// Words from `Cx::set_ime_vocabulary`, sorted by key; the index is the learning order.
    town: Vec<TownWord>,
    town_order: Vec<u32>,
    mentions: Vec<String>,
    channels: Vec<String>,
    vocabulary_revision: Option<u64>,
}

impl Default for Predictor {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InlineKind {
    Ghost,
    Fix,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineOffer {
    pub token: String,
    pub first: String,
    pub kind: Option<InlineKind>,
    pub rest: String,
    pub others: Vec<String>,
}

impl InlineOffer {
    /// What the composer shows at the caret for a list of suggestions of `token`: the first
    /// as the rest of the word (`Ghost`) or as its correction (`Fix`), and up to two others.
    pub fn from_suggestions(token: &str, list: Vec<String>) -> Option<InlineOffer> {
        let mut list = list.into_iter();
        let first = list.next()?;
        let low = first.to_lowercase();
        let start = token.to_lowercase();
        let kind = if low == start {
            None
        } else if low.starts_with(&start) {
            Some(InlineKind::Ghost)
        } else {
            Some(InlineKind::Fix)
        };
        let rest = if kind == Some(InlineKind::Ghost) { first.chars().skip(token.chars().count()).collect() } else { String::new() };
        Some(InlineOffer { token: token.to_string(), first, kind, rest, others: list.take(2).collect() })
    }

    /// An exact match has no chip of its own, so the first alternative comes first.
    pub fn primary(&self) -> Option<&str> {
        if self.kind.is_some() { Some(&self.first) } else { self.others.first().map(|s| s.as_str()) }
    }
}

impl Predictor {
    pub fn new() -> Self {
        Self {
            base: base_words(),
            town: Vec::new(),
            town_order: Vec::new(),
            mentions: Vec::new(),
            channels: Vec::new(),
            vocabulary_revision: None,
        }
    }

    /// The number of words in the built-in dictionary.
    pub fn base_len(&self) -> usize {
        self.base.len()
    }

    /// Takes the app's names and recent lines; only a new revision is read again.
    pub fn set_vocabulary(&mut self, vocab: &ImeVocabulary, rev: u64) {
        if self.vocabulary_revision == Some(rev) {
            return;
        }
        self.vocabulary_revision = Some(rev);
        self.mentions = vocab.mentions.clone();
        self.channels = vocab.channels.clone();
        let mut own: Vec<TownWord> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let base = self.base;
        let add = |own: &mut Vec<TownWord>, seen: &mut HashSet<String>, word: &str, rank: u16| {
            let key = word.to_lowercase();
            if key.is_empty() || Self::find_base(base, &key).is_some() || !seen.insert(key.clone()) {
                return;
            }
            own.push(TownWord { key, word: word.to_string(), rank });
        };
        for name in &vocab.mentions {
            for part in name.split_whitespace() {
                add(&mut own, &mut seen, part, MENTION_RANK);
            }
        }
        for line in &vocab.recent_words {
            for word in line_words(line) {
                let key = word.to_lowercase();
                // A line's own typo of a common word is not learned.
                let near = Self::slip(&key, |k| Self::find_base(base, k));
                if near.is_none_or(|e| e.rank >= TYPO_RANK) {
                    add(&mut own, &mut seen, &key, HEARD_RANK);
                }
            }
        }
        let mut order: Vec<u32> = (0..own.len() as u32).collect();
        order.sort_by(|&a, &b| own[a as usize].key.cmp(&own[b as usize].key));
        self.town = order.iter().map(|&i| own[i as usize].clone()).collect();
        self.town_order = order;
    }

    fn find_base(base: &'static [(&'static str, u16)], key: &str) -> Option<Entry<'static>> {
        base.binary_search_by(|(w, _)| cmp_lower(w, key)).ok().map(|i| Entry { word: base[i].0, rank: base[i].1 })
    }

    fn find(&self, key: &str) -> Option<Entry<'_>> {
        Self::find_base(self.base, key).or_else(|| {
            self.town
                .binary_search_by(|w| w.key.as_str().cmp(key))
                .ok()
                .map(|i| Entry { word: &self.town[i].word, rank: self.town[i].rank })
        })
    }

    fn base_prefix(&self, prefix: &str) -> &'static [(&'static str, u16)] {
        let base = self.base;
        let lo = base.partition_point(|(w, _)| cmp_lower(w, prefix) == Ordering::Less);
        let hi = lo + base[lo..].partition_point(|(w, _)| starts_with_lower(w, prefix));
        &base[lo..hi]
    }

    fn town_prefix(&self, prefix: &str) -> std::ops::Range<usize> {
        let lo = self.town.partition_point(|w| w.key.as_str() < prefix);
        let hi = lo + self.town[lo..].partition_point(|w| w.key.starts_with(prefix));
        lo..hi
    }

    /// The commonest word one slip away: two letters swapped, or a neighbouring key. A swap is
    /// the likelier of the two. At most some seven lookups a letter.
    fn slip<'a>(typed: &str, find: impl Fn(&str) -> Option<Entry<'a>>) -> Option<Entry<'a>> {
        let chars: Vec<char> = typed.chars().collect();
        let mut best = None;
        let mut score = u32::MAX;
        let mut variant = String::with_capacity(typed.len() + 4);
        let mut consider = |variant: &str, weight: u32| {
            let entry = find(variant).or_else(|| match short(variant) {
                Some(full) if !also_word(variant) => find(&full.to_lowercase()),
                _ => None,
            });
            if let Some(entry) = entry {
                let s = (entry.rank as u32 + 20) * weight;
                if s < score {
                    score = s;
                    best = Some(entry);
                }
            }
        };
        for i in 0..chars.len() {
            if i + 1 < chars.len() && chars[i + 1] != chars[i] {
                variant.clear();
                variant.extend(&chars[..i]);
                variant.push(chars[i + 1]);
                variant.push(chars[i]);
                variant.extend(&chars[i + 2..]);
                consider(&variant, 1);
            }
            for letter in neighbors(chars[i]) {
                variant.clear();
                variant.extend(&chars[..i]);
                variant.push(letter);
                variant.extend(&chars[i + 1..]);
                consider(&variant, 4);
            }
        }
        best
    }

    /// Up to three words for `token`, the word before the caret.
    pub fn suggest(&self, token: &str, caps: bool) -> Vec<String> {
        if let Some(mark) = token.chars().next().filter(|c| *c == '@' || *c == '#') {
            let typed = token[1..].to_lowercase();
            let names = if mark == '@' { &self.mentions } else { &self.channels };
            return names
                .iter()
                .filter(|n| n.to_lowercase().starts_with(&typed))
                .take(3)
                .map(|n| format!("{mark}{n}"))
                .collect();
        }
        let typed = token.to_lowercase();
        if typed.is_empty() || !typed.chars().all(is_letter_or_apostrophe) {
            return Vec::new();
        }
        let mut best: [Option<Candidate>; 3] = [None, None, None];
        for &(word, rank) in self.base_prefix(&typed) {
            if word.len() != typed.len() {
                keep_best(&mut best, ((rank, 0, 0), word));
            }
        }
        for i in self.town_prefix(&typed) {
            let w = &self.town[i];
            if w.key != typed {
                keep_best(&mut best, ((w.rank, 1, self.town_order[i]), &w.word));
            }
        }
        let completions = best.iter().flatten().map(|(_, w)| *w);
        let exact = self.find(&typed);
        let short = short(&typed);
        let near = if exact.is_none() && short.is_none() { Self::slip(&typed, |k| self.find(k)) } else { None };
        let found: Vec<&str> = if let Some(exact) = exact {
            [exact.word].into_iter().chain(short).chain(completions).collect()
        } else if let Some(short) = short {
            [short].into_iter().chain(completions).collect()
        } else if best[0].is_none() {
            near.map(|e| e.word).into_iter().collect()
        } else {
            completions.chain(near.map(|e| e.word)).collect()
        };
        let mut out: Vec<String> = Vec::with_capacity(3);
        for word in found {
            let word = shaped(word, token, caps);
            if !out.contains(&word) {
                out.push(word);
            }
            if out.len() == 3 {
                break;
            }
        }
        out
    }

    /// What the space bar should make of `word`, or `None` to leave it. `at_start`: it starts a
    /// sentence. A word the town knows, a name and mixed capitals are left alone.
    pub fn correct(&self, word: &str, at_start: bool, caps: bool) -> Option<String> {
        let typed = word.to_lowercase();
        if typed.is_empty() || !typed.bytes().all(|b| b.is_ascii_lowercase() || b == b'\'') {
            return None;
        }
        if typed == "i" {
            return if word == "I" { None } else { Some("I".to_string()) };
        }
        if word.len() < 2 || !word.is_ascii() {
            return None;
        }
        let rest = &word[1..];
        let all_caps = word == word.to_uppercase();
        if if all_caps { !caps } else { rest != rest.to_lowercase() } {
            return None;
        }
        if let Some(full) = short(&typed) {
            if !also_word(&typed) {
                return Some(shaped(full, word, caps));
            }
        }
        if self.find(&typed).is_some() || (!at_start && !all_caps && word.as_bytes()[0] != typed.as_bytes()[0]) {
            return None;
        }
        let near = Self::slip(&typed, |k| self.find(k))?;
        // A short word is as likely a name or an abbreviation as a slip: only the commonest replace it.
        (typed.len() > 3 || near.rank < SHORT_FIX_RANK).then(|| shaped(near.word, word, caps))
    }

    /// How likely each letter `a..=z` is to follow `token`, from 0 to 1 for the likeliest: the
    /// words it starts, the commoner counting for more. All zero when nothing follows.
    pub fn next_letters(&self, token: &str) -> [f32; 26] {
        let mut weights = [0f64; 26];
        let typed = token.to_lowercase();
        if typed.is_empty() || !typed.bytes().all(|b| b.is_ascii_lowercase() || b == b'\'') {
            return [0.0; 26];
        }
        let n = typed.len();
        let mut add = |key: &[u8], rank: u16| {
            if let Some(&next) = key.get(n) {
                let next = next.to_ascii_lowercase();
                if next.is_ascii_lowercase() {
                    weights[(next - b'a') as usize] += 1.0 / (1.0 + rank as f64 * 0.015);
                }
            }
        };
        for &(word, rank) in self.base_prefix(&typed) {
            add(word.as_bytes(), rank);
        }
        for i in self.town_prefix(&typed) {
            add(self.town[i].key.as_bytes(), self.town[i].rank);
        }
        let most = weights.iter().cloned().fold(0.0, f64::max);
        let mut out = [0f32; 26];
        if most > 0.0 {
            for (o, w) in out.iter_mut().zip(weights) {
                *o = (w / most) as f32;
            }
        }
        out
    }
}

/// English for the keyboard's suggestions and corrections, the commonest words first.
pub(crate) const WORDS: &str = "\
    the to and I a of that you it in is for on they this with be have are not as at we do but from \
    or by was an if can what so my me all will just your one there about out up when get like would \
    more no he which them know time some could people now has its been how our who new see did then \
    than other into only go also make use these after first well way even want because any most us \
    here good over think take back work very still should need much through where those too really \
    going something say right look down day two may before great little being between never off \
    same another while might last must own find thing many give why long used help try again each \
    made such both few life old always come tell part around three put end does got every under big \
    read hand place high keep point next home small let found set best sure better yes thank thanks \
    please sorry hello hi hey okay ok yeah yep nope lol btw imo tbh lmk idk brb thx pls ya yo np \
    omg afaik fyi asap aka etc vs gonna wanna gotta kinda sorta dunno I'm don't it's that's can't \
    you're I'll I've didn't doesn't won't isn't wasn't we're they're let's wouldn't shouldn't \
    couldn't aren't weren't haven't hasn't hadn't he's she's there's here's what's who's where's \
    how's you've you'll you'd we've we'll we'd they've they'll they'd I'd it'll that'll could've \
    would've should've might've must've ain't y'all o'clock am were had having done doing said says \
    saying goes went gone gets getting gotten makes making knows knew known knowing thinks thought \
    thinking takes took taken taking sees saw seen seeing comes came coming wants wanted wanting \
    looks looked looking uses using finds finding gives gave given giving tells told telling asks \
    asked asking works worked working seems seemed feel feels felt feeling tries tried trying leave \
    leaves left leaving call calls called calling keeps kept lets begin began begun starts start \
    started starting show shows showed shown showing hear heard hearing play played playing run \
    runs ran running move moved moving live lived living believe believed hold held bring brought \
    happen happened happens write writes wrote written writing provide provided sit sat stand stood \
    lose lost pay paid meet met include included continue continued learn learned change changed \
    changes changing lead led understand understood watch watched follow followed stop stopped \
    create created speak spoke spoken allow allowed add added adds adding spend spent grow grew \
    grown open opened opening walk walked win won offer offered remember remembered love loved \
    consider considered appear appeared buy bought wait waited waiting serve served die died send \
    sends sent sending expect expected build builds built building stay stayed fall fell fallen cut \
    reach reached kill remain remained suggest suggested raise raised pass passed sell sold require \
    required report reported decide decided pull pulled push pushed check checked checking fix \
    fixed fixes fixing break broke broken breaks breaking test tested testing tests drop dropped \
    pick picked choose chose chosen share shared sharing close closed closing save saved saving \
    load loaded loading delete deleted remove removed removing update updated updates updating \
    upload download install installed launch launched restart restarted reload refresh sync synced \
    connect connected connecting disconnect pair paired pairing invite invited join joined joining \
    type typed typing click clicked tap tapped scroll scrolled zoom press pressed swipe drag \
    dragged paste pasted copy copied select selected search searched replace replaced edit edited \
    editing review reviewed merge merged merging commit committed commits deploy deployed ship \
    shipped shipping release released land landed landing revert reverted rebase compile compiled \
    debug debugged crash crashed freeze froze hang hung lag lagged render rendered rendering draw \
    drew drawn paint painted animate design designed plan planned planning implement implemented \
    improve improved improving refactor measure measured profile profiled optimize optimized speed \
    slow slowed fail failed failing fails succeed solve solved handle handled support supported \
    explain explained discuss discussed agree agreed disagree answer answered reply replied message \
    messaged chat chatted notify notified mention mentioned post posted publish published comment \
    commented attach attached record recorded listen listened mute muted unmute enable enabled \
    disable disabled toggle switch switched turn turned verify verified confirm confirmed cancel \
    cancelled approve approved reject rejected assign assigned track tracked screen screened filter \
    filtered sort sorted group grouped split combine combined accept achieve act admit affect \
    afford aim announce apologize apply argue arrange arrive assume attack attend avoid bake \
    balance ban base beat become beg behave belong bend bet bind bite blame bleed bless blow boil \
    bomb book borrow bounce bow brake breathe breed brush bubble burn burst bury calculate camp \
    care carry carve catch cause challenge charge chase cheat cheer chew claim clap clean clear \
    climb cling coach coil collect color comb command communicate compare compete complain complete \
    concentrate concern confess confuse conquer contain contribute cook correct cost cough count \
    cover crack crawl cross crush cry cure curl curve cycle damage dance dare deal decay deceive \
    decorate delay delight deliver depend describe desert deserve destroy detect develop dig \
    disappear discover dislike divide double doubt drain dream dress drink drip drive drown dry \
    dust earn eat educate embarrass employ empty encourage enjoy enter entertain escape examine \
    excite excuse exercise exist expand explode extend face fade fasten fear feed fence fetch fight \
    file fill film fire fit flap flash float flood flow flower fly fold fool force forget forgive \
    form frame frighten fry gather gaze glow glue grab grate grease greet grin grip groan guarantee \
    guard guess guide hammer harass harm hate haunt head heal heap heat hide hit hook hop hope \
    hover hug hum hunt hurry hurt identify ignore imagine impress inform inject injure instruct \
    intend interest interfere interrupt introduce invent irritate itch jail jam jog joke judge \
    juggle jump kick kiss kneel knit knock knot label laugh level license lick lie light list lock \
    man manage march mark marry match mate matter meddle melt memorize mend milk mine miss mix moan \
    mourn muddle mug multiply murder nail name nest nod note notice number obey object observe \
    obtain occur offend order overflow owe pack paddle park pat pause peck pedal peel peep perform \
    permit phone pinch pine plant plug poke polish pop possess pour practice pray preach precede \
    prefer prepare present preserve pretend prevent prick print produce program promise protect \
    prove pump punch puncture punish pursue question queue race radiate rain realize receive \
    recognize reduce reflect refuse regret reign rejoice relax rely remind repair repeat request \
    rescue resist respect respond rest retire return reward rhyme ride ring rinse risk rob rock \
    roll rot rub ruin rule rush sack sail satisfy scare scatter scold scorch scrape scratch scream \
    screw scrub seal separate settle shade shake shame shape shave shelter shine shiver shock shoot \
    shop shout shrug shut sigh sign signal sin sing sink sip ski skip slap sleep slide slip smash \
    smell smile smoke snatch sneeze sniff snore snow soak sound spare spark sparkle spell spill \
    spin spit spoil spot spray sprout squash squeak squeal squeeze stain stamp stare steal steer \
    step stick stir stitch store strap strengthen stretch strike strip stroke struggle study stuff \
    subtract suck suffer suit supply suppose surprise surround suspect suspend swear sweep swim \
    swing talk tame taste teach tear tease telephone tempt terrify thaw tick tickle tie tip tire \
    touch tour tow trace trade train transport trap travel treat tremble trick trip trot trouble \
    trust tug tumble twist undress unite unlock unpack untidy vanish visit wail wake wander warm \
    warn wash waste water wave wear weigh welcome whine whip whirl whisper whistle wink wipe wish \
    wobble wonder worry wrap wreck wrestle wriggle yawn yell zip person year world child eye woman \
    week case government company problem fact money lot night word business issue side kind house \
    service friend father power hour game line member law car city community president team minute \
    idea body information parent others office door health art war history party result morning \
    reason research girl guy moment air teacher education foot boy age policy process music market \
    sense nation college death experience effect class control field development role effort rate \
    heart drug leader voice wife police mind price decision son view relationship town road arm \
    difference value action model season society tax director position player paper space ground \
    event official center couple site project activity star table court oil situation industry \
    figure street image data picture piece product doctor wall patient worker news movie north \
    technology baby computer attention tree source organization hair century evidence window \
    culture chance brother energy period summer opportunity term letter condition choice daughter \
    administration south husband floor campaign material population economy medical hospital church \
    future security bank west sport board subject officer behavior performance top goal bed author \
    blood agency nature movement page series language response animal factor decade article east \
    artist scene stock career treatment approach size dog fund media individual quality pressure \
    resource meeting disease success cup amount ability staff recognition character growth loss \
    degree region television box training election food standard bill app apps code files folder \
    link links pages tab tabs button buttons menu icon photo video audio text font theme layout \
    card grid row column panel sidebar header footer bar title notes doc docs document boards task \
    tasks issues bug bugs feature features error errors warning log logs version branch server \
    client network connection internet wifi device devices laptop desktop keyboard mouse display \
    camera microphone speaker battery memory disk storage cloud database query key keys password \
    account user users admin members setting settings option options mode state status invites \
    channel channels direct shares preview draft drafts posts thread suite frames pixel pixels \
    shader canvas widget widgets views gesture cursor caret selection clipboard undo redo offline \
    online safari chrome browser mac windows linux android ios iphone ipad makepad fab scope stage \
    sandbox slicer splash studio piano synth perf jit wasm rust cargo compiler runtime profiler \
    bench benchmark latency throughput renderer texture mesh geometry vertex pipeline buffer cache \
    atlas glyph reflow repaint animation transition accessibility endpoint protocol packet socket \
    handshake encrypt encryption signature token session neon claude qwen gemini codex agent agents \
    models prompt replies reader screening hub fleet node nodes lane lanes devhub hot patch \
    afternoon evening today tonight tomorrow yesterday weekend monday tuesday wednesday thursday \
    friday saturday sunday january february april june july august september october november \
    december spring autumn winter minutes hours second seconds weeks month months years date \
    calendar schedule deadline later soon early late already yet ago since until during within \
    without across along among against toward towards behind beyond above below near far inside \
    outside upon onto per via except despite unless whether although though however therefore \
    otherwise instead anyway anyhow meanwhile moreover furthermore besides indeed perhaps maybe \
    probably possibly definitely certainly absolutely actually basically literally honestly \
    seriously totally completely entirely exactly especially particularly generally usually \
    normally typically often sometimes occasionally rarely seldom frequently constantly quickly \
    slowly easily simply clearly obviously apparently recently currently finally eventually \
    suddenly immediately directly nearly almost quite rather pretty fairly enough less least \
    several none either neither different various certain whole half single multiple extra full \
    four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen \
    eighteen nineteen twenty thirty forty fifty sixty seventy eighty ninety hundred thousand \
    million billion zero third fourth fifth sixth seventh eighth ninth tenth once twice large young \
    important public bad able worse worst free true real special easy recent personal red difficult \
    available likely short current wrong private past foreign fine common poor natural significant \
    similar dead central happy serious ready simple physical general environmental financial blue \
    democratic dark entire legal religious cold final main green nice huge popular traditional \
    cultural wide particular awesome amazing cool perfect excellent fantastic wonderful terrible \
    awful horrible weird strange funny interesting boring exciting tired busy glad sad angry upset \
    worried scared afraid proud surprised confused curious lucky safe dangerous quick fast smooth \
    rough sharp soft hard heavy loud quiet bright dim wet dirty fresh stale rich cheap expensive \
    fair solid stable flaky smart dumb clever silly crazy sane calm wild tight loose thick thin \
    deep shallow narrow tall flat round square straight crisp neat messy tidy ugly beautiful lovely \
    cute elegant subtle obvious visible hidden local remote global native hybrid mobile modern \
    legacy latest previous original initial minor major critical urgent optional default custom \
    automatic manual active inactive secret valid invalid incorrect exact partial missing unique \
    duplicate random steady sudden constant frequent rare usual normal odd equal beneath beside \
    opposite throughout till underneath unlike versus myself yourself himself herself itself \
    ourselves yourselves themselves yours hers ours theirs anyone anything anywhere everyone \
    everything everywhere someone somewhere nobody nothing nowhere whoever whatever whenever \
    wherever whichever somehow somewhat elsewhere accident address adult advantage advice affair \
    agreement alarm angle apartment appearance apple appointment area argument army arrival \
    assistant association attempt attitude audience average award background bag ball band basis \
    basket bath battle beach bear beauty bedroom beer beginning behaviour belief bell belt benefit \
    bike bird birth birthday bit blade blank blanket block boat bone bonus boot border boss bottle \
    bottom bowl brain brave bread breakfast breast breath brick bridge brief bucket budget bunch \
    bus bush butter buyer cabinet cable cake cancer candidate candle candy cap capital captain \
    carpet cart cash cat category cell chain chair champion chapter charity chart cheek cheese \
    chemical chest chicken childhood chip chocolate cigarette circle citizen classic classroom \
    clerk climate clock closet cloth clothes club clue coast coat coffee coin collection \
    combination comfort commission committee communication comparison competition complaint complex \
    concept concert conclusion conference confidence conflict confusion consequence consideration \
    consist construction contact content contest context contract contribution conversation cookie \
    corner cotton couch country county courage course cousin cow craft cream creation creative \
    credit crew criticism crowd currency customer dad danger dawn dealer dear debate debt defense \
    definition delivery demand dentist department departure dependent deposit depression depth \
    description designer desire desk detail devil diamond diet difficulty dimension dinner \
    direction dirt disaster discipline discount discussion dish distance distribution district dot \
    downtown drama drawer drawing driver drunk due dump duty ear earth ease economics edge editor \
    effective efficiency egg elevator emergency emotion emphasis employee employer employment \
    engine engineer entertainment enthusiasm entrance entry environment equipment equivalent essay \
    establishment estate estimate exam example exchange excitement exit expert explanation \
    expression extension extent external failure familiar family fan farm farmer fat fault fee \
    feedback female finance finger finish fish fishing flight focus following football forever \
    formal fortune foundation freedom friendship front fruit fuel fun function funeral gain gallery \
    gap garage garbage garden gas gate gear gene gift girlfriend glass glove god gold golf grade \
    grand grandfather grandmother grass grocery guest guidance guitar habit hall hat height hell \
    highlight highway hire hole holiday homework honey horror horse host hotel housing human humor \
    ice ideal illegal imagination impact importance impression improvement incident income increase \
    independence indication inevitable inflation influence injury inspection inspector instance \
    instruction instrument insurance intention interaction internal international interview \
    introduction investment iron island item jacket job joint judgment juice junior jury kid king \
    kitchen knee knife knowledge lab lack ladder lady lake landscape lawyer layer leadership \
    leading league leather lecture leg length lesson library lift limit lip literature loan \
    location low luck lunch machine magazine mail maintenance male mall management manager manner \
    manufacturer map marketing marriage master math maximum meal meaning measurement meat medicine \
    medium membership mess metal method middle midnight minimum mirror mission mistake mixture \
    monitor mood mortgage mother motor mountain mouth mud muscle nasty necessary neck negative \
    negotiation nerve net newspaper noise nose novel nurse objective obligation occasion operation \
    opinion orange ordinary outcome oven owner pace package pain painting panic parking partner \
    passage passenger passion path patience pattern payment peace peak pen penalty pension pepper \
    percentage perception permission personality perspective phase philosophy phrase physics pie \
    pin pipe pitch pizza plane plastic plate platform pleasure plenty poem poet poetry politics \
    pollution pool positive possession possibility possible pot potato potential pound preference \
    preparation presence presentation pride priest primary principle prior priority prize procedure \
    profession professional professor profit progress promotion proof proper property proposal \
    protection psychology purchase purpose quantity quarter queen quit quote radio range rank ratio \
    raw reaction reading reality reception recipe recommendation recording recover reference \
    reflection refrigerator register regular relation relative relief religion rent replacement \
    representative republic reputation requirement reserve resident resolution resolve resort \
    responsibility restaurant reveal revenue revolution rice rip rise river roof room rope routine \
    royal safety salad salary sale salt sample sand sandwich satisfaction savings scale scheme \
    school science score script sea seat secretary section sector self senior sensitive sentence \
    sex she shift shirt shoe shopping shot shoulder shower sick significance silver singer sir \
    sister skill skin skirt sky slice sock software soil soldier solution song soup specialist \
    specific speech spirit spiritual spite spread statement station steak stomach storm story \
    strain stranger strategy strength stress string structure student stupid style substance sugar \
    suggestion sun supermarket surgery survey sweet sympathy system tackle tale tank target tea \
    teaching temperature temporary tennis tension theory therapy throat ticket toe tone tongue tool \
    tooth topic total tough tourist towel tower tradition traffic trainer translation \
    transportation trash truck truth tune uncle union unit universe university upper upstairs \
    vacation valuable variation variety vast vegetable vehicle vessel victim victory village virus \
    visual volume vote weakness wealth weather web wedding weight western wheel wind wine wing \
    winner witness wood worth writer yard yellow youth zone things days times ways names words \
    lines points sides kinds parts places cases groups problems questions answers ideas results \
    reasons friends teams games books versions messages chats codes screens projects towns phones \
    computers servers clients warnings comments reviews branches merges releases requests needs \
    needed keeping believing holding bringing happening sitting standing losing paying including \
    continuing learning understanding watching stopping creating speaking allowing spending growing \
    walking winning offering remembering loving considering appearing buying serving expecting \
    staying falling cutting reaching remaining suggesting raising passing selling requiring \
    reporting deciding pulling pushing picking choosing installing launching syncing inviting \
    clicking tapping scrolling zooming pressing swiping dragging pasting copying selecting \
    searching replacing reviewing committing deploying releasing reverting compiling debugging \
    crashing designing implementing measuring optimizing solving handling supporting explaining \
    discussing agreeing answering replying posting publishing listening enabling disabling \
    switching turning verifying confirming approving rejecting assigning tracking filtering sorting \
    grouping talked talks liked helped sounds means meant mean bigger smaller faster slower easier \
    harder newer older higher lower longer shorter earlier biggest smallest fastest easiest hardest \
    newest oldest highest lowest longest shortest earliest nicer cleaner clearer simpler noted \
    congrats congratulations cheers bye goodbye haha hehe wow oh ah hmm um uh yay oops ouch hooray \
    alright git ui ux pr kk yea ye eh yw gm gn ty huh cpu gpu ram dir api sql url css html json ssh \
    npm sdk usb pdf png jpg lan dev repo diff env enum struct impl async dock pill pong darn shit \
    damn crap vert frag lod ms kb mb gb fps hz mat shy pit rid ant ate bog cab dew dud fir foe gig \
    gut hew hoe hut imp irk jay jot lop mew mow nay nit nor oft pet pug ray rue sag sew sue tot van \
    vet vie vow wad wag wax wee yew zee oat elm yarn pun vim blit quad bud bum cog cot cue cub dab \
    dam den din dip doe dub dug dun dye ebb eel ego elk emu era ewe fad fax fed fen fez fib fig fin \
    flu fog fop fur gab gag gal gem gnu hag ham hem hen hex hog hue ink inn ion ire ivy jab jar jaw \
    jet jig jug jut keg kin lad lax lee lid lit lob lug mad mar maw max men mid mob mod mom mop nab \
    nag nap nib nil nip nob nub nun pad pal pan pap par paw pax pea peg pep pew pig pip ply pod poi \
    pow pox pro pry pub pup pus rag rap rat ref rib rig rim rod roe rug rum rut rye sac sap sax sis \
    sly sob sod sop sot sow soy spa spy sty sub sum sup tad tag tan tar tat tee thy tic tin tit tog \
    tom ton toy tub tun urn vat vex wan wed wig wit woe wok woo wry yak yam yap yaw yen yin yip zag \
    zap zed zen zig zit zoo ping nut";
