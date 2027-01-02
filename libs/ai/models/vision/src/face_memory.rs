//! The faces a device knows by name: a handful of [`crate::facenet`] embeddings per person in one
//! private JSON file on this machine. No picture is kept, and nothing leaves the machine.
//!
//! Every change is on disk before it returns. The file has one owner: a second open store
//! would overwrite the first one's changes. It is a regular file, never a link: a link's target
//! would keep the faces that [`FaceMemory::clear`] deletes.

use crate::facenet::{similarity, unit, FaceEmbedding, FACENET_EMBEDDING, FACENET_MODEL_ID};
use crate::{DiffusionError, Result};
use makepad_strict_json::{self as json, Value};
use std::fs::{self, File};
use std::io::{Error, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Views kept per person. When a new one does not fit, the most redundant view goes.
pub const MAX_PROTOTYPES: usize = 8;
/// Cosine similarity from which two faces count as one person.
pub const DEFAULT_THRESHOLD: f32 = 0.62;
/// How much closer the best person must be than the next one. Siblings look alike: saying
/// nothing beats calling a child by the other one's name.
pub const MIN_MARGIN: f32 = 0.06;
const MAX_NAME_CHARS: usize = 64;
const FILE_VERSION: i64 = 1;

#[derive(Clone, Debug, PartialEq)]
pub struct FaceMatch {
    pub name: String,
    /// Cosine similarity to the closest view of this person.
    pub confidence: f32,
    /// Distance to the next best person, None when nobody else is known.
    pub second_best_margin: Option<f32>,
}

#[derive(Clone)]
struct Person {
    name: String,
    prototypes: Vec<FaceEmbedding>,
}

pub struct FaceMemory {
    path: PathBuf,
    people: Vec<Person>,
}

fn bad(message: impl std::fmt::Display) -> DiffusionError {
    DiffusionError::model(format!("face memory: {message}"))
}

fn same_name(a: &str, b: &str) -> bool { a.to_lowercase() == b.to_lowercase() }

fn clean_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS || name.chars().any(char::is_control) {
        return Err(bad("a name is 1 to 64 printable characters"));
    }
    Ok(name)
}

/// The values of `fields` when `value` is an object of exactly those.
fn fields<'a, const N: usize>(value: &'a Value, names: [&str; N]) -> Result<[&'a Value; N]> {
    let Value::Obj(pairs) = value else { return Err(bad("the file has something else in an object's place")) };
    let mut found = [&Value::Null; N];
    for (slot, name) in found.iter_mut().zip(names) {
        *slot = value.get(name).ok_or_else(|| bad(format_args!("the file misses {name:?}")))?;
    }
    if pairs.len() != N { return Err(bad("the file has a field this version does not know")) }
    Ok(found)
}

fn list(value: &Value) -> Result<&[Value]> {
    value.as_arr().ok_or_else(|| bad("the file has something else in a list's place"))
}

fn parse_view(value: &Value) -> Option<FaceEmbedding> {
    let values = value.as_arr().filter(|values| values.len() == FACENET_EMBEDDING)?;
    let mut view = [0.0; FACENET_EMBEDDING];
    for (out, value) in view.iter_mut().zip(values) {
        *out = match value { Value::F64(v) => *v as f32, Value::Int(v) => *v as f32, _ => return None };
    }
    unit(&view)
}

fn parse_people(path: &Path, bytes: &[u8]) -> Result<Vec<Person>> {
    let file = json::parse(bytes).map_err(|error| DiffusionError::json(path, error))?;
    // The version first: another one may have other fields.
    let version = file.get("version").and_then(Value::as_i64);
    if version != Some(FILE_VERSION) {
        return Err(bad(format_args!("the file is version {version:?}, not {FILE_VERSION}")));
    }
    let [_, model, records] = fields(&file, ["version", "model", "people"])?;
    if model.as_str() != Some(FACENET_MODEL_ID) {
        return Err(bad(format_args!("the file is for model {model:?}")));
    }
    let mut people: Vec<Person> = Vec::new();
    for record in list(records)? {
        let [name, views] = fields(record, ["name", "prototypes"])?;
        let name = clean_name(name.as_str().unwrap_or_default())?.to_string();
        if people.iter().any(|person| same_name(&person.name, &name)) {
            return Err(bad("the file names one person twice"));
        }
        let views = list(views)?;
        if views.is_empty() || views.len() > MAX_PROTOTYPES {
            return Err(bad(format_args!("the file has {} views of one person", views.len())));
        }
        let prototypes = views.iter().map(parse_view).collect::<Option<Vec<_>>>()
            .ok_or_else(|| bad(format_args!("the file has a view that is not {FACENET_EMBEDDING} usable numbers")))?;
        people.push(Person { name, prototypes });
    }
    Ok(people)
}

fn write_people(people: &[Person]) -> String {
    let people = people.iter().map(|person| {
        let views = person.prototypes.iter()
            .map(|view| Value::Arr(view.iter().map(|v| Value::F64(f64::from(*v))).collect()));
        json::obj(vec![("name", json::s(person.name.as_str())), ("prototypes", Value::Arr(views.collect()))])
    });
    json::obj(vec![
        ("version", Value::Int(FILE_VERSION)),
        ("model", json::s(FACENET_MODEL_ID)),
        ("people", Value::Arr(people.collect())),
    ]).to_json()
}

impl FaceMemory {
    /// Opens the store at `path`, empty when there is no file yet. A damaged file is an error
    /// and keeps its contents; a readable-by-others file becomes private.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let people = match read_private(&path) {
            Ok(Some(bytes)) => parse_people(&path, &bytes)?,
            Ok(None) => Vec::new(),
            Err(error) => return Err(DiffusionError::io(path, error.to_string())),
        };
        Ok(Self { path, people })
    }

    /// Adds a view of `name`, a new person or a known one (letter case does not matter).
    ///
    /// It takes the caller's word for who this is: [`Self::identify`] first, because one face
    /// under two names is recognised as neither.
    pub fn enroll(&mut self, name: &str, embedding: FaceEmbedding) -> Result<()> {
        let name = clean_name(name)?;
        let view = unit(&embedding).ok_or_else(|| bad("the embedding is zero or not finite"))?;
        let mut people = self.people.clone();
        match people.iter_mut().find(|person| same_name(&person.name, name)) {
            Some(person) => {
                person.prototypes.push(view);
                if person.prototypes.len() > MAX_PROTOTYPES { drop_most_redundant(&mut person.prototypes) }
            }
            None => people.push(Person { name: name.to_string(), prototypes: vec![view] }),
        }
        self.commit(people)
    }

    /// Who this is, when the closest person reaches `threshold` and is clearly closer than anyone
    /// else. A threshold that is no cosine (outside -1..=1, NaN) matches nobody.
    pub fn identify(&self, embedding: &FaceEmbedding, threshold: f32) -> Option<FaceMatch> {
        if !(-1.0..=1.0).contains(&threshold) { return None }
        let face = unit(embedding)?;
        let mut best: Option<(&Person, f32)> = None;
        let mut second: Option<f32> = None;
        for person in &self.people {
            let score = person.prototypes.iter().map(|view| similarity(view, &face)).fold(-1.0, f32::max);
            if best.is_none_or(|(_, top)| score > top) {
                second = best.map(|(_, top)| top);
                best = Some((person, score));
            } else if second.is_none_or(|next| score > next) {
                second = Some(score);
            }
        }
        let (person, confidence) = best?;
        let second_best_margin = second.map(|second| confidence - second);
        (confidence >= threshold && second_best_margin.is_none_or(|margin| margin >= MIN_MARGIN))
            .then(|| FaceMatch { name: person.name.clone(), confidence, second_best_margin })
    }

    /// Deletes a person, on disk too. False when the name is unknown.
    pub fn forget(&mut self, name: &str) -> Result<bool> {
        let mut people = self.people.clone();
        people.retain(|person| !same_name(&person.name, name.trim()));
        if people.len() == self.people.len() { return Ok(false) }
        self.commit(people)?;
        Ok(true)
    }

    /// Deletes everyone, on disk too.
    pub fn clear(&mut self) -> Result<()> { self.commit(Vec::new()) }

    pub fn list_names(&self) -> Vec<&str> { self.people.iter().map(|person| person.name.as_str()).collect() }

    pub fn path(&self) -> &Path { &self.path }

    /// Memory follows the disk: a failed write changes neither. When only the last step fails,
    /// putting the folder entry on the disk, both have the change and the error says that a
    /// power cut may still undo it.
    fn commit(&mut self, people: Vec<Person>) -> Result<()> {
        let failed = |error: Error| DiffusionError::io(&self.path, error.to_string());
        replace_private(&self.path, write_people(&people).as_bytes()).map_err(failed)?;
        let synced = sync_folder(&self.path).map_err(failed);
        self.people = people;
        synced
    }
}

/// Of the two most similar views, drops the one closer to the rest.
fn drop_most_redundant(views: &mut Vec<FaceEmbedding>) {
    let mut worst = (0, f32::NEG_INFINITY, f32::NEG_INFINITY);
    for (i, view) in views.iter().enumerate() {
        let (mut nearest, mut sum) = (f32::NEG_INFINITY, 0.0);
        for (j, other) in views.iter().enumerate() {
            if i != j {
                let score = similarity(view, other);
                nearest = nearest.max(score);
                sum += score;
            }
        }
        if (nearest, sum) > (worst.1, worst.2) { worst = (i, nearest, sum) }
    }
    views.remove(worst.0);
}

/// What is at `path` itself, no link followed: a regular file, or None for nothing.
fn regular_file(path: &Path) -> std::io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(found) if found.file_type().is_file() => Ok(Some(found)),
        Ok(_) => Err(Error::new(ErrorKind::InvalidInput, "not a regular file")),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The contents of the private file at `path`, None when there is none.
fn read_private(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let Some(found) = regular_file(path)? else { return Ok(None) };
    let mut file = File::open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let opened = file.metadata()?;
        if (opened.dev(), opened.ino()) != (found.dev(), found.ino()) {
            return Err(Error::other("the file was replaced while it was opened"));
        }
        if opened.mode() & 0o777 != 0o600 { file.set_permissions(fs::Permissions::from_mode(0o600))? }
    }
    let mut bytes = Vec::with_capacity(found.len() as usize);
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// Replaces `path` in one step with a file only this user can read.
fn replace_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if path.file_name().is_none() { return Err(Error::new(ErrorKind::InvalidInput, "not a file path")) }
    if let Some(folder) = path.parent().filter(|folder| !folder.as_os_str().is_empty()) {
        fs::create_dir_all(folder)?;
    }
    regular_file(path)?;
    let (temp, mut file) = create_temp(path)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let written = written.and_then(|()| fs::rename(&temp, path));
    // `create_new` made it, so it is ours to remove.
    if written.is_err() { let _ = fs::remove_file(&temp); }
    written
}

/// A new private file beside `path`. A name that is taken, by a crash or by anyone else, is
/// left alone and the next one tried.
fn create_temp(path: &Path) -> std::io::Result<(PathBuf, File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    loop {
        let mut name = std::ffi::OsString::from(".");
        name.push(path.file_name().unwrap_or_default());
        name.push(format!(".{}.{}.tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let temp = path.with_file_name(name);
        match options.open(&temp) {
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            opened => return opened.map(|file| (temp, file)),
        }
    }
}

/// Puts the rename of `path` on the disk.
fn sync_folder(path: &Path) -> std::io::Result<()> {
    // Windows has no such call for a folder.
    #[cfg(unix)]
    {
        let folder = path.parent().filter(|folder| !folder.as_os_str().is_empty()).unwrap_or(Path::new("."));
        File::open(folder)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("face-memory-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            Self(path)
        }
        fn open(&self) -> Result<FaceMemory> { FaceMemory::open(self.0.join("duck/faces.json")) }
    }
    impl Drop for TempDir {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    /// `cos` along `axis`, the rest along `other`.
    fn face(axis: usize, other: usize, cos: f32) -> FaceEmbedding {
        let mut out = [0.0; FACENET_EMBEDDING];
        out[axis] = cos;
        out[other] = (1.0 - cos * cos).sqrt();
        out
    }

    #[test]
    fn every_enrolled_angle_identifies_and_strangers_do_not() {
        let dir = TempDir::new("angles");
        let mut memory = dir.open().unwrap();
        assert_eq!(memory.identify(&face(0, 1, 1.0), 0.0), None);
        memory.enroll(" Ada ", face(0, 1, 1.0)).unwrap();
        memory.enroll("ada", face(2, 1, 1.0)).unwrap();
        assert_eq!(memory.list_names(), ["Ada"]);
        for view in [face(0, 9, 0.8), face(2, 9, 0.8)] {
            let found = memory.identify(&view, DEFAULT_THRESHOLD).unwrap();
            assert_eq!((found.name.as_str(), found.second_best_margin), ("Ada", None));
            assert!((found.confidence - 0.8).abs() < 1e-5);
        }
        assert_eq!(memory.identify(&face(0, 9, 0.6), DEFAULT_THRESHOLD), None);
        // Length does not matter, direction does.
        assert!(memory.identify(&face(0, 9, 0.8).map(|v| v * 30.0), DEFAULT_THRESHOLD).is_some());
        // A threshold that is no cosine opens nothing, not even to the same face.
        for threshold in [f32::NEG_INFINITY, f32::INFINITY, f32::NAN, -1.01, 1.01] {
            assert_eq!(memory.identify(&face(0, 1, 1.0), threshold), None, "{threshold}");
        }
        assert!(memory.identify(&face(0, 9, 0.1), -1.0).is_some());
    }

    #[test]
    fn a_face_between_two_siblings_gets_no_name() {
        let dir = TempDir::new("siblings");
        let mut memory = dir.open().unwrap();
        memory.enroll("Ada", face(0, 1, 1.0)).unwrap();
        memory.enroll("Bo", face(1, 0, 1.0)).unwrap();
        assert_eq!(memory.identify(&face(0, 1, 0.72), DEFAULT_THRESHOLD), None);
        let found = memory.identify(&face(1, 0, 0.9), DEFAULT_THRESHOLD).unwrap();
        assert_eq!(found.name, "Bo");
        assert!((found.second_best_margin.unwrap() - (0.9 - 0.19f32.sqrt())).abs() < 1e-5);
    }

    #[test]
    fn a_full_person_keeps_the_most_different_views() {
        let dir = TempDir::new("full");
        let mut memory = dir.open().unwrap();
        for axis in 0..MAX_PROTOTYPES { memory.enroll("Ada", face(axis, 100, 1.0)).unwrap() }
        for i in 0..5 { memory.enroll("Ada", face(0, 101 + i, 0.99)).unwrap() }
        assert_eq!(memory.people[0].prototypes.len(), MAX_PROTOTYPES);
        for axis in 0..MAX_PROTOTYPES {
            assert!(memory.identify(&face(axis, 100, 1.0), 0.95).is_some(), "view {axis}");
        }
    }

    #[test]
    fn changes_are_on_disk_private_and_exact() {
        let dir = TempDir::new("disk");
        let mut memory = dir.open().unwrap();
        let odd: FaceEmbedding = unit(&std::array::from_fn(|i| ((i * 37 % 101) as f32 - 50.0) * 0.013)).unwrap();
        memory.enroll("Zoë \"Z\"", odd).unwrap();
        memory.enroll("Bo", face(3, 4, 0.5)).unwrap();
        let again = dir.open().unwrap();
        assert_eq!(again.list_names(), ["Zoë \"Z\"", "Bo"]);
        assert!(similarity(&again.people[0].prototypes[0], &odd) > 0.999_999);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(memory.path()).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(std::fs::read_dir(memory.path().parent().unwrap()).unwrap().count(), 1, "no temp file stays");

        assert!(memory.forget("BO").unwrap());
        assert!(!memory.forget("Bo").unwrap());
        assert_eq!(dir.open().unwrap().list_names(), ["Zoë \"Z\""]);
        assert!(!std::fs::read_to_string(memory.path()).unwrap().contains("Bo"));
        memory.clear().unwrap();
        assert!(dir.open().unwrap().list_names().is_empty());
    }

    #[test]
    fn bad_input_and_failed_writes_change_nothing() {
        let dir = TempDir::new("bad");
        let mut memory = dir.open().unwrap();
        memory.enroll("Ada", face(0, 1, 1.0)).unwrap();
        for value in [f32::NAN, f32::INFINITY] {
            let mut broken = face(0, 1, 1.0);
            broken[7] = value;
            assert!(memory.enroll("Bo", broken).is_err());
            assert_eq!(memory.identify(&broken, 0.0), None);
        }
        assert!(memory.enroll("Bo", [0.0; FACENET_EMBEDDING]).is_err());
        for name in ["", "  ", "a\nb", &"x".repeat(65)] { assert!(memory.enroll(name, face(1, 0, 1.0)).is_err()) }
        assert_eq!(memory.list_names(), ["Ada"]);

        let good = std::fs::read_to_string(memory.path()).unwrap();
        for text in [
            "{", "", &good.replace(FACENET_MODEL_ID, "other"), &good.replacen("[[", "[[1.0,", 1),
            &good.replacen(":1,", ":2,", 1),
            // Damage a lenient reader would take: text after the end, a repeated key, an unknown one.
            &format!("{good}{good}"), &format!("{good} x"),
            &good.replacen('{', "{\"people\":[],", 1),
            &good.replacen("{\"name\":", "{\"name\":\"Bo\",\"name\":", 1),
            &good.replacen('{', "{\"note\":1,", 1),
        ] {
            assert_ne!(*text, good);
            std::fs::write(memory.path(), text).unwrap();
            assert!(dir.open().is_err());
            assert_eq!(std::fs::read_to_string(memory.path()).unwrap(), *text);
        }

        // A folder in the file's place is refused.
        std::fs::remove_file(memory.path()).unwrap();
        std::fs::create_dir_all(memory.path().join("x")).unwrap();
        assert!(memory.enroll("Bo", face(1, 0, 1.0)).is_err());
        assert_eq!(memory.list_names(), ["Ada"]);
        assert_eq!(std::fs::read_dir(memory.path().parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn names_that_are_taken_stay_untouched() {
        let dir = TempDir::new("temp");
        let mut memory = dir.open().unwrap();
        memory.enroll("Ada", face(0, 1, 1.0)).unwrap();
        // The counter is shared with the other tests: take a run of the names to come.
        let (first, _) = create_temp(memory.path()).unwrap();
        fs::remove_file(&first).unwrap();
        let text = first.to_str().unwrap().strip_suffix(".tmp").unwrap();
        let (stem, number) = text.rsplit_once('.').unwrap();
        let number: u64 = number.parse().unwrap();
        let taken: Vec<PathBuf> = (1..200).map(|i| PathBuf::from(format!("{stem}.{}.tmp", number + i))).collect();
        for path in &taken { fs::write(path, "someone else's").unwrap() }
        memory.enroll("Bo", face(1, 0, 1.0)).unwrap();
        for path in &taken { assert_eq!(fs::read_to_string(path).unwrap(), "someone else's") }
        assert_eq!(dir.open().unwrap().list_names(), ["Ada", "Bo"]);
        assert_eq!(fs::read_dir(memory.path().parent().unwrap()).unwrap().count(), taken.len() + 1);
    }

    #[cfg(unix)]
    #[test]
    fn links_are_refused_and_loose_permissions_are_closed() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = TempDir::new("links");
        let mut memory = dir.open().unwrap();
        memory.enroll("Ada", face(0, 1, 1.0)).unwrap();
        let path = memory.path().to_path_buf();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(dir.open().unwrap().list_names(), ["Ada"]);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        let target = path.with_file_name("elsewhere.json");
        fs::rename(&path, &target).unwrap();
        let good = fs::read(&target).unwrap();
        for to in [&target, &path.with_file_name("nowhere")] {
            symlink(to, &path).unwrap();
            assert!(dir.open().is_err());
            assert!(memory.enroll("Bo", face(1, 0, 1.0)).is_err() && memory.clear().is_err());
            assert_eq!(memory.list_names(), ["Ada"]);
            assert!(fs::symlink_metadata(&path).unwrap().file_type().is_symlink());
            fs::remove_file(&path).unwrap();
        }
        assert_eq!(fs::read(&target).unwrap(), good);
    }
}
