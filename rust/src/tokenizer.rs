//! Experimental xref token families. Only the benchmark selects experiments.
use crate::linker::IdentifierPool;
use crate::retrieval::{BlockerIndex, Key};
use crate::store::{EntityIndex, Projection, Selection};
use rigour_core::names::{AnalyzeConfig, NamePartTag, NameTypeTag, SymbolCategory, analyze_names};
use rigour_core::text::{normalize::casefold, tokenize::tokenize_name, translit::maybe_ascii};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

pub type Metadata = HashMap<String, (bool, String, Vec<String>, HashMap<String, String>)>;
struct Schema {
    tag: NameTypeTag,
    properties: HashMap<String, String>,
}

pub struct Tokenizer {
    projection: Projection,
    schemas: HashMap<String, Schema>,
    part_tags: Vec<(String, NamePartTag)>,
    normalize: bool,
    digits: bool,
    symbols: bool,
    substitute: bool,
    translit: bool,
}

impl Tokenizer {
    pub fn new(meta: Metadata, parts: Vec<Key>, experiments: Vec<String>) -> Result<Self, String> {
        let mut schemas = HashMap::new();
        let mut projection = Projection::default();
        for (name, (matchable, kind, ancestors, properties)) in meta {
            use NameTypeTag::*;
            let tag = [PER, ORG, ENT, OBJ, UNK]
                .into_iter()
                .find(|t| t.value() == kind)
                .ok_or_else(|| format!("unknown name type {kind}"))?;
            projection.ancestors.insert(name.clone(), ancestors);
            if matchable {
                projection.matchable.insert(name.clone());
            }
            schemas.insert(name, Schema { tag, properties });
        }
        let mut part_tags = Vec::new();
        for (prop, key) in parts {
            use NamePartTag::*;
            let tag = [GIVEN, FAMILY, MIDDLE, HONORIFIC, SUFFIX, NICK]
                .into_iter()
                .find(|t| t.value() == key)
                .ok_or_else(|| format!("unknown part tag {key}"))?;
            part_tags.push((prop, tag));
        }
        projection.properties = schemas
            .values()
            .flat_map(|s| s.properties.keys())
            .chain(part_tags.iter().map(|(k, _)| k))
            .cloned()
            .collect();
        let mut t = Self {
            projection,
            schemas,
            part_tags,
            normalize: false,
            digits: false,
            symbols: false,
            substitute: false,
            translit: false,
        };
        for exp in experiments {
            match exp.as_str() {
                "normalize" => t.normalize = true,
                "digits" => t.digits = true,
                "symbols" => t.symbols = true,
                "substitute" => {
                    t.substitute = true;
                    t.symbols = true;
                }
                "translit" => t.translit = true,
                _ => return Err(format!("unknown experiment {exp}")),
            }
        }
        Ok(t)
    }

    fn tokens(&self, schema: &Schema, values: &[(String, String)]) -> Vec<Key> {
        let mut terms = BTreeSet::new();
        let mut names = Vec::new();
        for (prop, value) in values {
            match schema.properties.get(prop).map(String::as_str) {
                Some("name") => names.push(value.clone()),
                Some("identifier") => {
                    let id = if self.normalize {
                        value
                            .chars()
                            .filter(|c| c.is_alphanumeric())
                            .collect::<String>()
                            .to_uppercase()
                    } else {
                        value.clone()
                    };
                    if !id.is_empty() {
                        terms.insert(("identifier".into(), id));
                    }
                    if self.digits {
                        for n in value
                            .split(|c: char| !c.is_ascii_digit())
                            .filter(|s| s.len() >= 6)
                        {
                            terms.insert(("identifier".into(), n.to_owned()));
                        }
                    }
                }
                Some("date")
                    if value.len() == 10
                        && value.as_bytes()[4] == b'-'
                        && value.as_bytes()[7] == b'-'
                        && value
                            .bytes()
                            .enumerate()
                            .all(|(i, b)| matches!(i, 4 | 7) || b.is_ascii_digit()) =>
                {
                    terms.insert(("date".into(), value.clone()));
                }
                _ => {}
            }
        }
        names.sort();
        names.dedup();
        let mut emit = |field: &str, part: &str| {
            if !part.is_empty() {
                terms.insert((field.to_owned(), part.to_owned()));
                if self.translit && field == "np" && !part.is_ascii() {
                    let ascii = casefold(&maybe_ascii(part, false));
                    if !ascii.is_empty() {
                        terms.insert((field.to_owned(), ascii));
                    }
                }
            }
        };
        if self.symbols {
            let tags = self
                .part_tags
                .iter()
                .map(|(prop, tag)| {
                    (
                        *tag,
                        values
                            .iter()
                            .filter(|(p, _)| p == prop)
                            .map(|(_, v)| v.clone())
                            .collect(),
                    )
                })
                .collect::<Vec<_>>();
            // Disable rewriting so substitution can be compared on the same literal parts.
            let config = AnalyzeConfig {
                phonetics: false,
                numerics: false,
                consolidate: false,
                rewrite: false,
                ..Default::default()
            };
            for name in analyze_names(schema.tag, &names, &tags, &config) {
                let mut covered = HashSet::new();
                for span in &name.spans {
                    let sym = &span.symbol;
                    if sym.category == SymbolCategory::INITIAL {
                        continue;
                    }
                    covered.extend(span.parts.iter().copied());
                    emit("sy", &format!("{}:{}", sym.category.value(), sym.id));
                }
                emit("name", &name.norm_form);
                for (i, p) in name.parts.iter().enumerate() {
                    if !self.substitute || !covered.contains(&i) {
                        emit("np", &p.form);
                    }
                }
            }
        } else {
            for name in names {
                let parts = tokenize_name(&casefold(&name), 1);
                emit("name", &parts.join(" "));
                for p in parts {
                    emit("np", &p);
                }
            }
        }
        terms.into_iter().collect()
    }

    pub fn build(
        &self,
        store: &EntityIndex,
        pool: &IdentifierPool,
        selection: &Selection<'_>,
        index: &mut BlockerIndex,
    ) -> Result<(f64, f64, f64), Box<dyn std::error::Error + Send + Sync>> {
        let start = Instant::now();
        let mut tokenize = Duration::ZERO;
        let mut insert = Duration::ZERO;
        let mut batch = Vec::with_capacity(5000);
        store.project(pool, selection, &self.projection, |id, schema, values| {
            let t = Instant::now();
            let tokens = self.tokens(&self.schemas[schema], values);
            batch.push((id.to_owned(), schema.to_owned(), tokens));
            tokenize += t.elapsed();
            if batch.len() == 5000 {
                let t = Instant::now();
                index.add_batch(&batch)?;
                batch.clear();
                insert += t.elapsed();
            }
            Ok(())
        })?;
        let t = Instant::now();
        if !batch.is_empty() {
            index.add_batch(&batch)?;
        }
        insert += t.elapsed();
        Ok((
            (start.elapsed() - tokenize - insert).as_secs_f64(),
            tokenize.as_secs_f64(),
            insert.as_secs_f64(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tokens(experiments: &[&str], values: &[(&str, &str)]) -> Vec<Key> {
        let metadata = HashMap::from([(
            "Company".into(),
            (
                true,
                "ORG".into(),
                vec![],
                HashMap::from([
                    ("name".into(), "name".into()),
                    ("id".into(), "identifier".into()),
                    ("date".into(), "date".into()),
                ]),
            ),
        )]);
        let tok = Tokenizer::new(
            metadata,
            vec![],
            experiments.iter().map(|x| x.to_string()).collect(),
        )
        .unwrap();
        tok.tokens(
            &tok.schemas["Company"],
            &values
                .iter()
                .map(|(p, v)| (p.to_string(), v.to_string()))
                .collect::<Vec<_>>(),
        )
    }
    #[test]
    fn exact_and_numeric_identifiers() {
        let values = [
            ("id", "pl-000098/23"),
            ("id", "pl-000098/23"),
            ("date", "2000"),
            ("date", "1999-02-01"),
        ];
        let exact = tokens(&[], &values);
        assert_eq!(
            exact,
            vec![
                ("date".into(), "1999-02-01".into()),
                ("identifier".into(), "pl-000098/23".into())
            ]
        );
        let terms = tokens(&["normalize", "digits"], &values);
        assert_eq!(terms.len(), 3);
        assert!(terms.contains(&("identifier".into(), "PL00009823".into())));
        assert!(terms.contains(&("identifier".into(), "000098".into())));
    }
    #[test]
    fn casefold_and_transliterate() {
        let values = [("name", "Straße Москва"), ("name", "STRASSE Москва")];
        let plain = tokens(&[], &values);
        assert!(plain.contains(&("name".into(), "strasse москва".into())));
        let both = tokens(&["translit"], &values);
        assert!(both.len() > plain.len());
        assert!(plain.iter().all(|term| both.contains(term)));
        assert_eq!(both, tokens(&["translit"], &[values[1], values[0]]));
    }
    #[test]
    fn symbols_replace_only_covered_parts() {
        let values = [("name", "Xqzzz GmbH")];
        let extra = tokens(&["symbols"], &values);
        let replaced = tokens(&["substitute"], &values);
        assert!(extra.contains(&("np".into(), "gmbh".into())));
        assert!(!replaced.contains(&("np".into(), "gmbh".into())));
        assert!(replaced.contains(&("np".into(), "xqzzz".into())));
        assert!(replaced.contains(&("name".into(), "xqzzz gmbh".into())));
        assert!(replaced.iter().any(|(field, _)| field == "sy"));
    }
}
