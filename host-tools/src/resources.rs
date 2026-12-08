use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use libbpf_rs::{MapCore, MapFlags};
use serde::Deserialize;
use serde::de::{Error, MapAccess, Visitor};

use crate::Result;

pub(crate) const MAX_RESOURCES: u32 = 64;
pub(crate) const BINDING_SIZE: usize = 68;
pub(crate) type Binding = ([u8; 16], [u8; BINDING_SIZE]);

pub(crate) struct Resource {
    pub path: PathBuf,
    pub slot: u32,
}

pub(crate) struct Resources(BTreeMap<String, Resource>);

pub(crate) fn read_map<T: serde::de::DeserializeOwned>(
    variable: &str,
) -> Result<BTreeMap<String, T>> {
    match std::env::var(variable) {
        Ok(value) => parse_map(&value).map_err(|error| format!("{variable}: {error}").into()),
        Err(std::env::VarError::NotPresent) => Ok(BTreeMap::new()),
        Err(error) => Err(error.into()),
    }
}

fn parse_map<T: serde::de::DeserializeOwned>(
    value: &str,
) -> serde_json::Result<BTreeMap<String, T>> {
    struct UniqueNames<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for UniqueNames<T> {
        type Value = BTreeMap<String, T>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an object with unique protected resource names")
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut entries = BTreeMap::new();
            while let Some((name, value)) = map.next_entry::<String, T>()? {
                match entries.entry(name) {
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(value);
                    }
                    std::collections::btree_map::Entry::Occupied(entry) => {
                        return Err(A::Error::custom(format!(
                            "duplicate protected resource `{}`",
                            entry.key()
                        )));
                    }
                }
            }
            Ok(entries)
        }
    }

    use serde::Deserializer;
    let mut json = serde_json::Deserializer::from_str(value);
    let entries = json.deserialize_map(UniqueNames(std::marker::PhantomData))?;
    json.end()?;
    Ok(entries)
}

impl Resources {
    pub fn load(fixture: &Path) -> Result<Self> {
        let extras = read_map::<PathBuf>("TARU_PROTECTED_FILES")?;
        if extras.len() >= MAX_RESOURCES as usize {
            return Err("at most 63 additional protected files are supported".into());
        }
        let mut entries = BTreeMap::from([(
            "fixture".into(),
            Resource {
                path: fixture.into(),
                slot: 0,
            },
        )]);
        for (i, (name, path)) in extras.into_iter().enumerate() {
            if name == "fixture"
                || name.is_empty()
                || name.len() > 64
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
            {
                return Err(format!("invalid protected resource name: {name}").into());
            }
            entries.insert(
                name,
                Resource {
                    path,
                    slot: i as u32 + 1,
                },
            );
        }
        Ok(Self(entries))
    }

    pub fn get(&self, name: &str) -> Option<&Resource> {
        self.0.get(name)
    }

    pub fn entries(&self) -> impl Iterator<Item = (&str, &Resource)> {
        self.0
            .iter()
            .map(|(name, resource)| (name.as_str(), resource))
    }

    pub fn bindings(&self) -> Result<Vec<Binding>> {
        let mut seen = BTreeSet::new();
        self.0
            .iter()
            .map(|(name, resource)| {
                let key = identity(&resource.path)?;
                if !seen.insert(key) {
                    return Err("protected resource paths must identify distinct inodes".into());
                }
                let mut binding = [0; BINDING_SIZE];
                binding[..4].copy_from_slice(&resource.slot.to_ne_bytes());
                binding[4..4 + name.len()].copy_from_slice(name.as_bytes());
                Ok((key, binding))
            })
            .collect()
    }

    pub fn verify(&self, map: &impl MapCore) -> Result<()> {
        let bindings = self.bindings()?;
        if map.keys().count() != bindings.len() {
            return Err("configured resources do not match the pinned catalog size".into());
        }
        for (key, binding) in bindings {
            if map.lookup(&key, MapFlags::ANY)?.as_deref() != Some(&binding) {
                return Err(
                    "protected file identity changed or differs from pinned catalog".into(),
                );
            }
        }
        Ok(())
    }
}

fn identity(path: &Path) -> Result<[u8; 16]> {
    if !path.is_absolute() || path.canonicalize()? != path {
        return Err(format!(
            "protected file needs a canonical absolute path: {}",
            path.display()
        )
        .into());
    }
    for parent in path.ancestors().skip(1) {
        let info = parent.symlink_metadata()?;
        if !info.is_dir() || info.uid() != 0 || info.mode() & 0o022 != 0 {
            return Err(format!(
                "protected file ancestor must be root-controlled: {}",
                parent.display()
            )
            .into());
        }
    }
    let info = path.symlink_metadata()?;
    if !info.is_file() || info.uid() != 0 || info.mode() & 0o022 != 0 {
        return Err(format!(
            "protected resource must be a root-controlled regular file: {}",
            path.display()
        )
        .into());
    }
    let device = (libc::major(info.dev()) << 20) | libc::minor(info.dev());
    let mut key = [0; 16];
    key[..8].copy_from_slice(&info.ino().to_ne_bytes());
    key[8..12].copy_from_slice(&device.to_ne_bytes());
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::parse_map;

    #[test]
    fn duplicate_names_do_not_override_read_policy() {
        let error = parse_map::<String>(r#"{"report":"deny","report":"allow"}"#).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("duplicate protected resource `report`")
        );
    }
}
