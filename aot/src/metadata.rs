// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Reachability metadata: the reflection registrations and resource rules
//! of GraalVM's `META-INF/native-image/**/reachability-metadata.json` (its
//! `reflection` and `resources` arrays) and of the older
//! `reflect-config.json` (a top-level array) and `resource-config.json`
//! (`resources.includes` regular expressions), read from every classpath
//! directory and jar.

use std::io::Read;
use std::path::Path;

use serde_json::Value;

/// One registered type and the members registered with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Registration {
    /// Internal name of the class whose reachability enables this entry
    /// (`condition.typeReached`, or the older `typeReachable`).
    pub condition: Option<String>,
    /// Internal name of the registered class.
    pub class: String,
    pub all_declared_fields: bool,
    pub all_public_fields: bool,
    pub all_declared_methods: bool,
    pub all_public_methods: bool,
    pub all_declared_constructors: bool,
    pub all_public_constructors: bool,
    /// Members to list, not to call (`queryAll...`).
    pub query_declared_methods: bool,
    pub query_public_methods: bool,
    pub query_constructors: bool,
    /// All members are listed, as of any type `reachability-metadata.json` names.
    pub listed: bool,
    pub fields: Vec<String>,
    /// Name (`<init>` for constructors) and parameter descriptors, `None`
    /// when `parameterTypes` is absent (every overload).
    pub methods: Vec<(String, Option<Vec<String>>)>,
}

impl Registration {
    /// Whether the entry's members are only listed.
    pub fn only_queries(&self) -> bool {
        let queries = self.query_declared_methods || self.query_public_methods;
        (queries || self.query_constructors)
            && !(self.all_declared_fields
                || self.all_public_fields
                || self.all_declared_methods
                || self.all_public_methods
                || self.all_declared_constructors
                || self.all_public_constructors)
            && self.fields.is_empty()
            && self.methods.is_empty()
    }
}

/// Classpath resources an entry embeds in the image once its condition
/// class is reached.
#[derive(Debug, Clone)]
pub struct ResourceRule {
    pub condition: Option<String>,
    /// Anchored over the resource name (`a/b.txt`, no leading `/`).
    pub pattern: regex::Regex,
}

impl ResourceRule {
    /// The resource called `name`.
    pub fn exactly(name: &str) -> Result<ResourceRule, String> {
        let pattern = regex::Regex::new(&format!("^{}$", regex::escape(name)));
        Ok(ResourceRule {
            condition: None,
            pattern: pattern.map_err(|e| e.to_string())?,
        })
    }

    pub fn matches(&self, name: &str) -> bool {
        self.pattern.is_match(name)
    }
}

/// A dynamic proxy class to generate: its interfaces in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyRule {
    pub condition: Option<String>,
    /// Internal names.
    pub interfaces: Vec<String>,
}

/// Everything the classpath's metadata registers.
#[derive(Debug, Default)]
pub struct Metadata {
    pub reflection: Vec<Registration>,
    pub resources: Vec<ResourceRule>,
    pub proxies: Vec<ProxyRule>,
}

const FILES: [&str; 4] = [
    "reachability-metadata.json",
    "reflect-config.json",
    "resource-config.json",
    "proxy-config.json",
];
const ROOT: &str = "META-INF/native-image/";

/// Every registration and resource rule on `classpath`, in classpath order
/// and, within an entry, by file path.
pub fn read_classpath(classpath: &[std::path::PathBuf]) -> Result<Metadata, String> {
    let mut out = Metadata::default();
    for entry in classpath {
        for (name, text) in metadata_files(entry)? {
            let at = |e: String| format!("{name}: {e}");
            if name.ends_with("proxy-config.json") {
                out.proxies.extend(parse_proxies(&text).map_err(at)?);
                continue;
            }
            if !name.ends_with("resource-config.json") {
                out.reflection.extend(parse(&text).map_err(at)?);
                out.proxies.extend(parse_proxies(&text).map_err(at)?);
            }
            out.resources.extend(parse_resources(&text).map_err(at)?);
        }
    }
    Ok(out)
}

/// The proxy classes in one metadata file: `reflection` entries whose
/// `type` is `{"proxy": [interfaces]}`, or a `proxy-config.json` array of
/// `{"interfaces": [...]}` objects or plain interface arrays.
pub fn parse_proxies(text: &str) -> Result<Vec<ProxyRule>, String> {
    let root: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let names = |v: &Value| -> Option<Vec<String>> {
        v.as_array()?
            .iter()
            .map(|i| i.as_str().map(internal))
            .collect()
    };
    let condition = |e: &Value| {
        e.get("condition").and_then(|c| {
            c.get("typeReached")
                .or_else(|| c.get("typeReachable"))
                .and_then(Value::as_str)
                .map(internal)
        })
    };
    let mut out = Vec::new();
    let entries = match &root {
        Value::Array(a) => a.clone(),
        Value::Object(o) => match o.get("reflection") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    for e in &entries {
        let interfaces = e
            .get("type")
            .and_then(|t| t.get("proxy"))
            .or_else(|| e.get("interfaces"))
            .and_then(names)
            .or_else(|| names(e));
        if let Some(interfaces) = interfaces.filter(|i| !i.is_empty()) {
            out.push(ProxyRule {
                condition: condition(e),
                interfaces,
            });
        }
    }
    Ok(out)
}

/// The resource rules in one metadata file: `{"glob": ...}` entries of a
/// `resources` array, or the older `resources.includes` patterns.
pub fn parse_resources(text: &str) -> Result<Vec<ResourceRule>, String> {
    let root: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let condition = |e: &Value| {
        e.get("condition").and_then(|c| {
            c.get("typeReached")
                .or_else(|| c.get("typeReachable"))
                .and_then(Value::as_str)
                .map(internal)
        })
    };
    let mut out = Vec::new();
    match root.get("resources") {
        Some(Value::Array(entries)) => {
            for e in entries {
                if let Some(b) = e.get("bundle").and_then(Value::as_str) {
                    out.push(bundle(condition(e), b)?);
                }
                if let Some(glob) = e.get("glob").and_then(Value::as_str) {
                    out.push(ResourceRule {
                        condition: condition(e),
                        pattern: glob_regex(glob)?,
                    });
                }
                if let Some(p) = e.get("pattern").and_then(Value::as_str) {
                    out.push(ResourceRule {
                        condition: condition(e),
                        pattern: java_regex(p)?,
                    });
                }
            }
        }
        Some(Value::Object(o)) => {
            for e in o
                .get("includes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(p) = e.get("pattern").and_then(Value::as_str) {
                    out.push(ResourceRule {
                        condition: condition(e),
                        pattern: java_regex(p)?,
                    });
                }
            }
        }
        _ => {}
    }
    for e in root
        .get("bundles")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(b) = e.get("name").and_then(Value::as_str) {
            out.push(bundle(condition(e), b)?);
        }
    }
    Ok(out)
}

/// The properties files of resource bundle `name`, in every locale.
fn bundle(condition: Option<String>, name: &str) -> Result<ResourceRule, String> {
    let base = regex::escape(&name.replace('.', "/"));
    let pattern = regex::Regex::new(&format!("^{base}(_[^/]*)?[.]properties$"));
    Ok(ResourceRule {
        condition,
        pattern: pattern.map_err(|e| e.to_string())?,
    })
}

/// A GraalVM resource glob: `**` spans directories, `*` stays within one
/// name segment, everything else is literal.
fn glob_regex(glob: &str) -> Result<regex::Regex, String> {
    let mut out = String::from("^");
    let mut rest = glob.trim_start_matches('/');
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix("**") {
            out.push_str(".*");
            rest = r;
        } else if let Some(r) = rest.strip_prefix('*') {
            out.push_str("[^/]*");
            rest = r;
        } else {
            let c = rest.chars().next().unwrap_or_default();
            out.push_str(&regex::escape(&c.to_string()));
            rest = &rest[c.len_utf8()..];
        }
    }
    out.push('$');
    regex::Regex::new(&out).map_err(|e| e.to_string())
}

/// A `java.util.regex` pattern of `resource-config.json`, anchored; its
/// `\Q...\E` quotes become escapes (the regex crate has no quoting).
fn java_regex(pattern: &str) -> Result<regex::Regex, String> {
    let mut out = String::from("^(?:");
    let mut rest = pattern;
    while let Some(start) = rest.find("\\Q") {
        out.push_str(&rest[..start]);
        let quoted = &rest[start + 2..];
        let end = quoted.find("\\E").unwrap_or(quoted.len());
        out.push_str(&regex::escape(&quoted[..end]));
        rest = quoted.get(end + 2..).unwrap_or("");
    }
    out.push_str(rest);
    out.push_str(")$");
    regex::Regex::new(&out).map_err(|e| format!("resource pattern {pattern}: {e}"))
}

/// The services of the classpath's `META-INF/services` files and their
/// providers (internal names), a service's files joined in classpath order.
pub fn classpath_services(
    classpath: &[std::path::PathBuf],
) -> Result<Vec<(String, Vec<String>)>, String> {
    const PREFIX: &str = "META-INF/services/";
    let rules = [ResourceRule {
        condition: None,
        pattern: regex::Regex::new(&format!("^{PREFIX}[^/]+$")).map_err(|e| e.to_string())?,
    }];
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for entry in classpath {
        for (name, bytes) in classpath_resources(std::slice::from_ref(entry), &rules)? {
            let service = name[PREFIX.len()..].replace('.', "/");
            let at = match out.iter().position(|(s, _)| *s == service) {
                Some(i) => i,
                None => {
                    out.push((service, Vec::new()));
                    out.len() - 1
                }
            };
            for line in String::from_utf8_lossy(&bytes).lines() {
                let provider = line
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .replace('.', "/");
                if !provider.is_empty() && !out[at].1.contains(&provider) {
                    out[at].1.push(provider);
                }
            }
        }
    }
    Ok(out)
}

/// The resources of `classpath` that `rules` match, by name; a name present
/// in several entries is `name`, `name#1` and so on in their order. Class files are only those a rule
/// says it wants, not all that a wildcard covers.
pub fn classpath_resources(
    classpath: &[std::path::PathBuf],
    rules: &[ResourceRule],
) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut out: Vec<(String, Vec<u8>)> = Vec::new();
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut add = |out: &mut Vec<(String, Vec<u8>)>, name: String, bytes: Vec<u8>| {
        let n = seen.entry(name.clone()).or_default();
        out.push(match *n {
            0 => (name, bytes),
            n => (format!("{name}#{n}"), bytes),
        });
        *n += 1;
    };
    if rules.is_empty() {
        return Ok(out);
    }
    let wanted = |name: &str| {
        let class = name.ends_with(".class");
        rules
            .iter()
            .any(|r| (!class || r.pattern.as_str().ends_with("class$")) && r.matches(name))
    };
    for entry in classpath {
        if entry.is_dir() {
            let mut pending = vec![entry.clone()];
            while let Some(dir) = pending.pop() {
                for item in
                    std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?
                {
                    let path = item.map_err(|e| e.to_string())?.path();
                    if path.is_dir() {
                        pending.push(path);
                        continue;
                    }
                    let Ok(rel) = path.strip_prefix(entry) else {
                        continue;
                    };
                    let name = rel.to_string_lossy().replace('\\', "/");
                    if wanted(&name) {
                        let bytes =
                            std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                        add(&mut out, name, bytes);
                    }
                }
            }
        } else if entry.is_file() {
            let file =
                std::fs::File::open(entry).map_err(|e| format!("{}: {e}", entry.display()))?;
            let mut jar =
                zip::ZipArchive::new(file).map_err(|e| format!("{}: {e}", entry.display()))?;
            let names: Vec<String> = jar
                .file_names()
                .filter_map(|n| n.ok().map(|n| n.to_string()))
                .filter(|n| !n.ends_with('/') && wanted(n))
                .collect();
            for name in names {
                let mut bytes = Vec::new();
                jar.by_name(&name)
                    .map_err(|e| e.to_string())?
                    .read_to_end(&mut bytes)
                    .map_err(|e| format!("{}!{name}: {e}", entry.display()))?;
                add(&mut out, name, bytes);
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// The metadata files under `META-INF/native-image/` of a directory or jar.
fn metadata_files(entry: &Path) -> Result<Vec<(String, String)>, String> {
    let wanted = |path: &str| FILES.iter().any(|f| path.ends_with(&format!("/{f}")));
    let mut out = Vec::new();
    if entry.is_dir() {
        let mut pending = vec![entry.join(ROOT)];
        while let Some(dir) = pending.pop() {
            let Ok(list) = std::fs::read_dir(&dir) else {
                continue;
            };
            for item in list {
                let path = item.map_err(|e| e.to_string())?.path();
                let shown = path.display().to_string().replace('\\', "/");
                if path.is_dir() {
                    pending.push(path);
                } else if wanted(&shown) {
                    let text =
                        std::fs::read_to_string(&path).map_err(|e| format!("{shown}: {e}"))?;
                    out.push((shown, text));
                }
            }
        }
    } else if entry.is_file() {
        let file = std::fs::File::open(entry).map_err(|e| format!("{}: {e}", entry.display()))?;
        let mut jar =
            zip::ZipArchive::new(file).map_err(|e| format!("{}: {e}", entry.display()))?;
        let names: Vec<String> = jar
            .file_names()
            .filter_map(|n| n.ok().map(|n| n.to_string()))
            .filter(|n| n.starts_with(ROOT) && wanted(n))
            .collect();
        for name in names {
            let mut text = String::new();
            jar.by_name(&name)
                .map_err(|e| e.to_string())?
                .read_to_string(&mut text)
                .map_err(|e| format!("{}!{name}: {e}", entry.display()))?;
            out.push((format!("{}!{name}", entry.display()), text));
        }
    }
    out.sort();
    Ok(out)
}

/// The registrations in one metadata file.
pub fn parse(text: &str) -> Result<Vec<Registration>, String> {
    let root: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let entries = match &root {
        Value::Array(a) => a,
        Value::Object(o) => match o.get("reflection") {
            Some(Value::Array(a)) => a,
            Some(_) => return Err("`reflection` is not an array".into()),
            None => return Ok(Vec::new()),
        },
        _ => return Err("not a metadata object or array".into()),
    };
    let listed = root.is_object();
    let mut out = Vec::new();
    for e in entries {
        // Proxy and lambda types are objects, not names; not supported yet.
        let Some(class) = e
            .get("type")
            .or_else(|| e.get("name"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let flag = |key: &str| e.get(key).and_then(Value::as_bool).unwrap_or(false);
        let condition = e.get("condition").and_then(|c| {
            c.get("typeReached")
                .or_else(|| c.get("typeReachable"))
                .and_then(Value::as_str)
                .map(internal)
        });
        let names = |key: &str| -> Vec<&Value> {
            e.get(key)
                .and_then(Value::as_array)
                .map(|a| a.iter().collect())
                .unwrap_or_default()
        };
        let mut methods = Vec::new();
        for m in names("methods") {
            let name = m
                .get("name")
                .and_then(Value::as_str)
                .ok_or("method without a name")?;
            let params = match m.get("parameterTypes") {
                None => None,
                Some(p) => Some(
                    p.as_array()
                        .ok_or("`parameterTypes` is not an array")?
                        .iter()
                        .map(|t| {
                            t.as_str()
                                .map(descriptor)
                                .ok_or("parameter type is not a string")
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                ),
            };
            methods.push((name.to_string(), params));
        }
        out.push(Registration {
            condition,
            class: internal(class),
            all_declared_fields: flag("allDeclaredFields"),
            all_public_fields: flag("allPublicFields"),
            all_declared_methods: flag("allDeclaredMethods"),
            all_public_methods: flag("allPublicMethods"),
            all_declared_constructors: flag("allDeclaredConstructors"),
            all_public_constructors: flag("allPublicConstructors"),
            query_declared_methods: flag("queryAllDeclaredMethods"),
            query_public_methods: flag("queryAllPublicMethods"),
            query_constructors: flag("queryAllDeclaredConstructors")
                || flag("queryAllPublicConstructors"),
            fields: names("fields")
                .iter()
                .filter_map(|f| f.get("name").and_then(Value::as_str).map(str::to_string))
                .collect(),
            methods,
            listed,
        });
    }
    Ok(out)
}

/// `a.b.C` → `a/b/C`.
fn internal(java: &str) -> String {
    java.replace('.', "/")
}

/// The descriptor of a type written in source form: `int`, `a.b.C`,
/// `a.b.C[]`, or already as a JVM name (`[Ljava.lang.String;`).
pub fn descriptor(java: &str) -> String {
    if let Some(element) = java.strip_suffix("[]") {
        return format!("[{}", descriptor(element));
    }
    match java {
        "boolean" => "Z".into(),
        "byte" => "B".into(),
        "char" => "C".into(),
        "short" => "S".into(),
        "int" => "I".into(),
        "long" => "J".into(),
        "float" => "F".into(),
        "double" => "D".into(),
        "void" => "V".into(),
        a if a.starts_with('[') => internal(a),
        c => format!("L{};", internal(c)),
    }
}

#[cfg(test)]
mod tests;
