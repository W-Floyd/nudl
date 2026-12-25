// SPDX-License-Identifier: GPL-3.0-only

//! The marketing names of an archive's cars.
//!
//! `<root>/.nudl-names.json` holds what the vendor's listing calls each car, which no
//! other file of the archive does and which can't be derived from the model ID. `nudl
//! sync` merges every listing it reads into it, so a car keeps its last known name after
//! the vendor withdraws it.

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
pub struct Car {
    /// Marketing name including the model year and model name.
    pub name: String,
    /// Model name only.
    pub model: String,
}

/// By `<brand>/<region>/<model id>`.
pub type Cars = BTreeMap<String, Car>;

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

/// Add a car as listed. The first name listed for it stays, unless that was empty.
pub fn record(listed: &mut Cars, id: String, car: Car) {
    if listed.get(&id).is_none_or(|known| known.name.is_empty()) {
        listed.insert(id, car);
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

    /// Take over newly listed names, keeping cars not listed and names listed as empty.
    fn merge(&mut self, listed: Cars) {
        for (id, car) in listed {
            if !car.name.is_empty() || !self.cars.contains_key(&id) {
                self.cars.insert(id, car);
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
pub fn update(root: &Path, listed: Cars) -> Result<()> {
    let mut names = Names::load(root)?;
    let before = names.cars.clone();
    names.merge(listed);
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

    fn cars(list: &[(&str, &str, &str)]) -> Cars {
        let mut cars = Cars::new();
        for &(id, name, model) in list {
            record(&mut cars, id.to_owned(), Car { name: name.to_owned(), model: model.to_owned() });
        }
        cars
    }

    fn flat(cars: &Cars) -> Vec<(&str, &str, &str)> {
        cars.iter().map(|(id, c)| (id.as_str(), c.name.as_str(), c.model.as_str())).collect()
    }

    #[test]
    fn first_listed_name_wins_unless_empty() {
        let listed = cars(&[
            ("kia/US/A", "First", "A"),
            ("kia/US/A", "Second", "A2"),
            ("kia/US/B", "", "B"),
            ("kia/US/B", "Named", "B"),
            ("kia/US/B", "", "B"),
        ]);
        assert_eq!(flat(&listed), [("kia/US/A", "First", "A"), ("kia/US/B", "Named", "B")]);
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

        for again in [listed, cars(&[("kia/US/A", "2025 A", "A")]), Cars::new()] {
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
        update(&root, Cars::new()).unwrap();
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
