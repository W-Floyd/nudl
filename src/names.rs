// SPDX-License-Identifier: GPL-3.0-only

//! The marketing names of an archive's cars.
//!
//! `<root>/.nudl-names.json` holds what the vendor's listing calls each car, which no
//! other file of the archive does and which can't be derived from the model ID. `nudl
//! sync` merges every listing it reads into it, so a car keeps its last known name after
//! the vendor withdraws it. A few model IDs are several cars with different firmware; those
//! also have a name per version.

use std::{
    collections::BTreeMap,
    fs,
    io::{BufWriter, ErrorKind, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

pub const FILE_NAME: &str = ".nudl-names.json";
const FORMAT: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Name {
    /// Marketing name including the model year and model name.
    pub name: String,
    /// Model name only.
    pub model: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Car {
    #[serde(flatten)]
    pub name: Name,
    /// By firmware version, only if cars with different names were listed under this ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub versions: BTreeMap<String, Name>,
}

/// By `<brand>/<region>/<model id>`.
pub type Cars = BTreeMap<String, Car>;

/// What one run's listings call a model ID.
#[derive(Clone, Debug, Default)]
pub struct Listed {
    /// In the order listed, without those another route's name for the version overrides.
    names: Vec<Name>,
    versions: BTreeMap<String, Name>,
}

/// By `<brand>/<region>/<model id>`.
pub type Listing = BTreeMap<String, Listed>;

#[derive(Debug, Serialize, Deserialize)]
pub struct Names {
    pub format: u32,
    /// When `cars` last changed, RFC 3339.
    pub written: String,
    pub cars: Cars,
}

impl Default for Names {
    fn default() -> Self {
        Self {
            format: FORMAT,
            written: String::new(),
            cars: Cars::new(),
        }
    }
}

pub fn path(root: &Path) -> PathBuf {
    root.join(FILE_NAME)
}

/// Add a car as listed. The first name listed for a version stays, unless it was empty.
pub fn record(listing: &mut Listing, id: String, name: &Name, versions: &[String]) {
    let listed = listing.entry(id).or_default();
    let mut used = listed.names.is_empty();
    for version in versions {
        if listed.versions.get(version).is_none_or(|known| known.name.is_empty()) {
            listed.versions.insert(version.clone(), name.clone());
            used = true;
        }
    }
    if used {
        listed.names.push(name.clone());
    }
}

impl Listed {
    fn named(&self) -> impl Iterator<Item = &Name> {
        self.names.iter().filter(|n| !n.name.is_empty())
    }

    /// Whether cars with different names share the ID.
    fn is_shared(&self) -> bool {
        self.named().zip(self.named().skip(1)).any(|(a, b)| a.name != b.name)
    }

    /// The name for the ID as a whole: `known` while it is still listed, so that it doesn't
    /// depend on the vendor's order, else the first.
    fn pick(&self, known: &Name) -> Option<&Name> {
        self.named()
            .find(|n| *n == known)
            .or_else(|| self.named().find(|n| n.name == known.name))
            .or_else(|| self.named().next())
    }
}

impl Names {
    /// Read the names; none if there is no file. A file that can't be used is an error, so
    /// that the caller doesn't replace it.
    pub fn load(root: &Path) -> Result<Self> {
        let path = path(root);
        let data = match fs::read(&path) {
            Ok(d) => d,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("Failed to read {path:?}")),
        };
        let names: Self =
            serde_json::from_slice(&data).with_context(|| format!("Failed to parse {path:?}"))?;
        ensure!(names.format == FORMAT, "{path:?} has unknown format {}", names.format);

        Ok(names)
    }

    /// Take over newly listed names, keeping what is not listed or listed as empty.
    fn merge(&mut self, listing: Listing) {
        for (id, listed) in listing {
            let car = self.cars.entry(id).or_insert_with(|| Car {
                name: listed.names[0].clone(),
                versions: BTreeMap::new(),
            });
            if let Some(name) = listed.pick(&car.name) {
                car.name = name.clone();
            }
            // Once an ID has versions they are looked up first, so they must stay current
            // even when only one of its cars is still listed.
            if listed.is_shared() || !car.versions.is_empty() {
                for (version, name) in listed.versions {
                    if !name.name.is_empty() || !car.versions.contains_key(&version) {
                        car.versions.insert(version, name);
                    }
                }
            }
        }
    }

    /// Write the names through a temporary file, so a reader never sees half of one.
    pub fn save(mut self, root: &Path) -> Result<()> {
        self.written = jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string();

        let target = path(root);
        let tmp = root.join(format!("{FILE_NAME}.tmp"));
        {
            let file = fs::File::create(&tmp).with_context(|| format!("Failed to create {tmp:?}"))?;
            let mut out = BufWriter::new(file);
            serde_json::to_writer_pretty(&mut out, &self)?;
            writeln!(out)?;
            out.flush()?;
        }
        fs::rename(&tmp, &target).with_context(|| format!("Failed to rename {tmp:?}"))
    }
}

/// Merge listed cars into the names file. It is only written if a car changed, since
/// readers reload it by its modification time.
pub fn update(root: &Path, listing: Listing) -> Result<()> {
    let mut names = Names::load(root)?;
    let before = names.cars.clone();
    names.merge(listing);
    if names.cars == before {
        return Ok(());
    }

    names.save(root)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;

    fn temp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nudl-names-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Each car with one version, `v1`, so later rows for an ID are another route's.
    fn cars(list: &[(&str, &str, &str)]) -> Listing {
        let mut listing = Listing::new();
        for &(id, name, model) in list {
            add(&mut listing, id, name, model, &["v1"]);
        }
        listing
    }

    fn add(listing: &mut Listing, id: &str, name: &str, model: &str, versions: &[&str]) {
        let versions: Vec<String> = versions.iter().map(|v| (*v).to_owned()).collect();
        record(listing, id.to_owned(), &Name { name: name.to_owned(), model: model.to_owned() }, &versions);
    }

    /// Listings of `kia/TR/EV4_TUR`, as (name, versions); the model is the same as the name.
    fn ev4(list: &[(&str, &[&str])]) -> Listing {
        let mut listing = Listing::new();
        for &(name, versions) in list {
            add(&mut listing, "kia/TR/EV4_TUR", name, name, versions);
        }
        listing
    }

    fn flat(cars: &Cars) -> Vec<(&str, &str, &str)> {
        cars.iter()
            .map(|(id, c)| {
                assert!(c.versions.is_empty(), "{id} has one name");
                (id.as_str(), c.name.name.as_str(), c.name.model.as_str())
            })
            .collect()
    }

    /// The file from `cars` on, without whitespace between tokens.
    fn cars_json(root: &Path) -> String {
        let text = fs::read_to_string(path(root)).unwrap();
        text.split_once("\"cars\": ").unwrap().1.lines().map(str::trim).collect()
    }

    #[test]
    fn first_listed_name_wins_unless_empty() {
        let root = temp();
        update(&root, cars(&[
            ("kia/US/A", "First", "A"),
            ("kia/US/A", "Second", "A2"),
            ("kia/US/B", "", "B"),
            ("kia/US/B", "Named", "B"),
            ("kia/US/B", "", "B"),
        ]))
        .unwrap();
        assert_eq!(
            flat(&Names::load(&root).unwrap().cars),
            [("kia/US/A", "First", "A"), ("kia/US/B", "Named", "B")]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cars_sharing_an_id_are_named_by_version() {
        const F1: &str = "263C.CT1.TUR.ccNC.001.002.260312";
        const E1: &str = "263C.CT1E.TUR.ccNC.001.002.260312";
        const BOTH: &str = r#"{"kia/TR/EV4_TUR": {"name": "EV4 FASTBACK","model": "EV4 FASTBACK","versions": {"263C.CT1.TUR.ccNC.001.002.260312": {"name": "EV4 FASTBACK","model": "EV4 FASTBACK"},"263C.CT1E.TUR.ccNC.001.002.260312": {"name": "EV4","model": "EV4"}}}}}"#;

        // Each step is a run on the file the last one left: (what, listed, cars on disk).
        type Step<'a> = (&'a str, &'a [(&'a str, &'a [&'a str])], &'a str);
        let runs: &[&[Step]] = &[
            &[
                ("both", &[("EV4 FASTBACK", &[F1]), ("EV4", &[E1])], BOTH),
                ("other order", &[("EV4", &[E1]), ("EV4 FASTBACK", &[F1])], BOTH),
                ("empty names", &[("", &[E1]), ("", &[F1])], BOTH),
                (
                    "later versions, the old ones withdrawn",
                    &[("EV4", &["E2"]), ("EV4 FASTBACK", &["F2"])],
                    r#"{"kia/TR/EV4_TUR": {"name": "EV4 FASTBACK","model": "EV4 FASTBACK","versions": {"263C.CT1.TUR.ccNC.001.002.260312": {"name": "EV4 FASTBACK","model": "EV4 FASTBACK"},"263C.CT1E.TUR.ccNC.001.002.260312": {"name": "EV4","model": "EV4"},"E2": {"name": "EV4","model": "EV4"},"F2": {"name": "EV4 FASTBACK","model": "EV4 FASTBACK"}}}}}"#,
                ),
            ],
            &[
                ("one car", &[("A", &["1"])], r#"{"kia/TR/EV4_TUR": {"name": "A","model": "A"}}}"#),
                (
                    "a second joins, listed first",
                    &[("B", &["2"]), ("A", &["1"])],
                    r#"{"kia/TR/EV4_TUR": {"name": "A","model": "A","versions": {"1": {"name": "A","model": "A"},"2": {"name": "B","model": "B"}}}}}"#,
                ),
                (
                    "only the second is left, renamed and with a new version",
                    &[("C", &["2", "3"])],
                    r#"{"kia/TR/EV4_TUR": {"name": "C","model": "C","versions": {"1": {"name": "A","model": "A"},"2": {"name": "C","model": "C"},"3": {"name": "C","model": "C"}}}}}"#,
                ),
            ],
            &[(
                "two routes disagree on a version",
                &[("A", &["1"]), ("B", &["1"])],
                r#"{"kia/TR/EV4_TUR": {"name": "A","model": "A"}}}"#,
            )],
            &[(
                "two routes disagree on a version of a shared ID",
                &[("A", &["1"]), ("B", &["2"]), ("X", &["1"]), ("B", &["2"])],
                r#"{"kia/TR/EV4_TUR": {"name": "A","model": "A","versions": {"1": {"name": "A","model": "A"},"2": {"name": "B","model": "B"}}}}}"#,
            )],
            &[(
                "one name, several versions and routes",
                &[("A", &["1", "2"]), ("A", &["3"]), ("", &["4"])],
                r#"{"kia/TR/EV4_TUR": {"name": "A","model": "A"}}}"#,
            )],
        ];
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        for steps in runs {
            let root = temp();
            let mut before = String::new();
            for (what, listed, expected) in *steps {
                update(&root, ev4(listed)).unwrap();
                assert_eq!(cars_json(&root), *expected, "{what}");
                let modified = fs::metadata(path(&root)).unwrap().modified().unwrap();
                assert_eq!(modified == old, before == *expected, "{what}: written only if changed");
                fs::File::options().write(true).open(path(&root)).unwrap().set_modified(old).unwrap();
                (*expected).clone_into(&mut before);
            }
            fs::remove_dir_all(&root).unwrap();
        }
    }

    #[test]
    fn merges_into_the_file() {
        let root = temp();
        update(&root, cars(&[
            ("kia/US/WITHDRAWN", "2015 Gone", "Gone"),
            ("kia/US/RENAMED", "2024 Old", "Old"),
            ("kia/US/EMPTIED", "2023 Kept", "Kept"),
            ("hyundai/EU/OTHER", "IONIQ 5", "IONIQ 5"),
        ]))
        .unwrap();
        update(&root, cars(&[
            ("kia/US/RENAMED", "2024-25 New", "New"),
            ("kia/US/EMPTIED", "", ""),
            ("kia/US/ADDED", "2026 Added", "Added"),
            ("kia/US/NAMELESS", "", "Nameless"),
        ]))
        .unwrap();

        assert_eq!(flat(&Names::load(&root).unwrap().cars), [
            ("hyundai/EU/OTHER", "IONIQ 5", "IONIQ 5"),
            ("kia/US/ADDED", "2026 Added", "Added"),
            ("kia/US/EMPTIED", "2023 Kept", "Kept"),
            ("kia/US/NAMELESS", "", "Nameless"),
            ("kia/US/RENAMED", "2024-25 New", "New"),
            ("kia/US/WITHDRAWN", "2015 Gone", "Gone"),
        ]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unchanged_cars_leave_the_file_alone() {
        let root = temp();
        let listed = cars(&[("kia/US/A", "2025 A", "A"), ("kia/US/B", "2025 B", "B")]);
        update(&root, listed.clone()).unwrap();

        // Old enough that a rewrite shows in both the time and `written`.
        let text = r#"{"format":1,"written":"2001-02-03T04:05:06Z","cars":{"kia/US/A":{"name":"2025 A","model":"A"},"kia/US/B":{"name":"2025 B","model":"B"}}}"#;
        fs::write(path(&root), text).unwrap();
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        fs::File::options().write(true).open(path(&root)).unwrap().set_modified(time).unwrap();

        for again in [listed, cars(&[("kia/US/A", "2025 A", "A")]), Listing::new()] {
            update(&root, again).unwrap();
            assert_eq!(fs::read_to_string(path(&root)).unwrap(), text);
            assert_eq!(fs::metadata(path(&root)).unwrap().modified().unwrap(), time);
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn missing_file_is_empty() {
        let root = temp();
        assert_eq!(flat(&Names::load(&root).unwrap().cars), []);
        update(&root, Listing::new()).unwrap();
        assert!(!path(&root).exists(), "nothing to record");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unusable_files_are_left_as_they_are() {
        let root = temp();
        for bad in [
            &b""[..],
            b"not json",
            b"\xff\xfe",
            br#"{"format": 1, "written": "x", "cars": {"kia/US/A": {"na"#,
            br#"{"format": 1, "written": "x"}"#,
            br#"{"format": 2, "written": "x", "cars": {}}"#,
            br#"{"format": 2, "names": []}"#,
        ] {
            fs::write(path(&root), bad).unwrap();
            assert!(update(&root, cars(&[("kia/US/A", "2025 A", "A")])).is_err());
            assert_eq!(fs::read(path(&root)).unwrap(), bad);
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn json_on_disk() {
        let root = temp();
        update(&root, cars(&[
            ("kia/US/2025_26_EV6_USA", "2025-26 EV6", "EV6"),
            ("hyundai/EU/I5", "IONIQ 5", "IONIQ 5"),
        ]))
        .unwrap();

        let text = fs::read_to_string(path(&root)).unwrap();
        let written = Names::load(&root).unwrap().written;
        assert!(written.parse::<jiff::Timestamp>().is_ok(), "{written}");
        assert_eq!(written.len(), "2026-12-25T13:00:00Z".len(), "{written}");
        assert_eq!(
            text.replace(&written, "WRITTEN"),
            r#"{
  "format": 1,
  "written": "WRITTEN",
  "cars": {
    "hyundai/EU/I5": {
      "name": "IONIQ 5",
      "model": "IONIQ 5"
    },
    "kia/US/2025_26_EV6_USA": {
      "name": "2025-26 EV6",
      "model": "EV6"
    }
  }
}
"#
        );
        let files: Vec<_> = fs::read_dir(&root).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(files, [".nudl-names.json"], "no temporary file left");
        fs::remove_dir_all(&root).unwrap();
    }
}
