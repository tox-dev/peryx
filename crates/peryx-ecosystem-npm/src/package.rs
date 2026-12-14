use std::collections::BTreeMap;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256, Sha512};

#[derive(Default, Deserialize, Serialize)]
pub struct Package {
    pub name: String,
    #[serde(rename = "dist-tags")]
    pub tags: BTreeMap<String, String>,
    pub versions: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub time: BTreeMap<String, Value>,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}

impl Package {
    pub fn revise(&mut self) {
        self.fields
            .insert("_rev".into(), Value::String(uuid::Uuid::new_v4().to_string()));
    }

    pub fn valid(&self, name: &str) -> bool {
        self.name == name
            && self.versions.iter().all(|(version, manifest)| {
                valid_component(version)
                    && manifest["name"] == name
                    && manifest["version"] == *version
                    && manifest["dist"]["tarball"].is_string()
            })
    }
}

pub fn rewrite_manifest(root: &str, name: &str, version: &str, manifest: &mut Value, attested: bool) {
    let dist = &mut manifest["dist"];
    dist["tarball"] = format!("{root}/{name}/-/{}-{version}.tgz", basename(name)).into();
    if attested {
        dist["attestations"]["url"] = format!("{root}/-/npm/v1/attestations/{name}@{version}").into();
    }
}

#[derive(Deserialize)]
pub struct Publication {
    #[serde(rename = "_attachments")]
    pub attachments: Option<BTreeMap<String, Attachment>>,
    #[serde(flatten)]
    pub package: Package,
}

#[derive(Deserialize)]
pub struct Attachment {
    length: usize,
    data: String,
}

pub fn publication(name: &str, document: Publication) -> Option<(Package, Vec<u8>, Option<Value>)> {
    let Publication {
        attachments,
        mut package,
    } = document;
    let attachments = attachments?;
    if !package.valid(name) || package.versions.len() != 1 {
        return None;
    }
    let (version, manifest) = package.versions.iter_mut().next()?;
    semver::Version::parse(version).ok()?;
    if package.tags.is_empty()
        || package
            .tags
            .iter()
            .any(|(tag, target)| !valid_tag(tag) || target != version)
    {
        return None;
    }
    let attachment = attachments
        .get(&format!("{name}-{version}.tgz"))
        .or_else(|| attachments.get(&format!("{}-{version}.tgz", basename(name))))?;
    let bytes = STANDARD.decode(&attachment.data).ok()?;
    if bytes.len() != attachment.length || !verified(&manifest["dist"], &bytes) {
        return None;
    }
    manifest["dist"].as_object_mut()?.remove("attestations");
    let provenance = match attachments.len() {
        1 => None,
        2 => {
            let bundle = attachments.get(&format!("{name}-{version}.sigstore"))?;
            let attestation = provenance(bundle, name, version, &bytes)?;
            manifest["dist"]["attestations"] =
                serde_json::json!({"provenance":{"predicateType":attestation["predicateType"]}});
            Some(serde_json::json!({"attestations":[attestation]}))
        }
        _ => return None,
    };
    Some((package, bytes, provenance))
}

pub fn verified(dist: &Value, bytes: &[u8]) -> bool {
    if let Some(integrity) = dist.get("integrity") {
        let Some((algorithm, expected)) = integrity.as_str().and_then(|s| s.split_once('-')) else {
            return false;
        };
        let actual = match algorithm {
            "sha512" => STANDARD.encode(Sha512::digest(bytes)),
            "sha256" => STANDARD.encode(Sha256::digest(bytes)),
            "sha1" => STANDARD.encode(sha1::Sha1::digest(bytes)),
            _ => return false,
        };
        if expected != actual {
            return false;
        }
    } else if dist.get("shasum").is_none() {
        return false;
    }
    dist.get("shasum")
        .is_none_or(|hash| hash == &hex::encode(sha1::Sha1::digest(bytes)))
}

pub fn basename(name: &str) -> &str {
    name.split_once('/').map_or(name, |(_, file)| file)
}

pub fn parse_path(path: &str) -> Option<(&str, &str)> {
    let path = path.strip_suffix('/').unwrap_or(path);
    let start = if let Some(scoped) = path.strip_prefix('@') {
        let (scope, _) = scoped.split_once('/')?;
        if !valid_component(scope) {
            return None;
        }
        scope.len() + 2
    } else {
        0
    };
    let (file, rest) = path[start..].split_once('/').unwrap_or_else(|| (&path[start..], ""));
    let name = &path[..start + file.len()];
    (name.len() <= 214 && valid_component(file) && !file.starts_with(['.', '_']) && file != "-").then_some((name, rest))
}

pub fn valid_tag(tag: &str) -> bool {
    let range = tag.strip_prefix('~').unwrap_or(tag).trim_start_matches('v');
    valid_component(tag) && (range.starts_with('~') || semver::VersionReq::parse(range).is_err())
}

pub fn valid_component(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+".contains(&b))
}

fn provenance(attachment: &Attachment, name: &str, version: &str, bytes: &[u8]) -> Option<Value> {
    if attachment.data.len() > 1024 * 1024 || attachment.data.encode_utf16().count() != attachment.length {
        return None;
    }
    let bundle: Value = serde_json::from_str(&attachment.data).ok()?;
    let envelope = &bundle["dsseEnvelope"];
    let payload = STANDARD.decode(envelope["payload"].as_str()?).ok()?;
    let statement: Value = serde_json::from_slice(&payload).ok()?;
    let subject = &statement["subject"][0];
    let purl = format!("pkg:npm/{}@{version}", name.replace('@', "%40"));
    if statement["subject"].as_array()?.len() != 1
        || subject["name"] != purl
        || subject["digest"]["sha512"] != hex::encode(Sha512::digest(bytes))
        || envelope["signatures"].as_array()?.is_empty()
    {
        return None;
    }
    let predicate = statement["predicateType"].as_str()?;
    Some(serde_json::json!({"predicateType":predicate,"bundle":bundle}))
}
