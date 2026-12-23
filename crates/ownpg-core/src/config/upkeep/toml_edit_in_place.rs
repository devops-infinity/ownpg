use std::ops::Range;

use toml::Spanned;
use toml::de::{DeTable, DeValue};

use super::{Edited, Reading};

#[derive(Debug, Clone, Copy)]
pub(crate) struct Release {
    pub(crate) version: &'static str,
    pub(crate) at: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct GoneKey {
    pub(crate) path: &'static str,
    pub(crate) gone_in: &'static str,
    pub(crate) new_key: Option<&'static str>,
    pub(crate) why: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct OldDefault {
    pub(crate) path: &'static str,
    pub(crate) old_value: &'static str,
    pub(crate) until: Release,
    pub(crate) why: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Table {
    pub(crate) form_key: &'static str,
    pub(crate) form: i64,
    pub(crate) gone_keys: &'static [GoneKey],
    pub(crate) old_defaults: &'static [OldDefault],
}

struct Entry {
    path: Vec<String>,
    key_span: Range<usize>,
    value_span: Range<usize>,
}

impl Entry {
    fn is_at(&self, pattern: &str) -> bool {
        let mut parts = pattern.split('.');
        self.path
            .iter()
            .all(|name| parts.next().is_some_and(|part| part == "*" || part == name))
            && parts.next().is_none()
    }

    fn shown(&self) -> String {
        self.path.join(".")
    }
}

fn collect(table: &DeTable<'_>, folder: &[String], entries: &mut Vec<Entry>) {
    for (key, value) in table {
        let mut path = folder.to_vec();
        path.push(key.get_ref().to_string());
        add_entry(key.span(), value, path, entries);
    }
}

fn add_entry(
    key_span: Range<usize>,
    value: &Spanned<DeValue<'_>>,
    path: Vec<String>,
    entries: &mut Vec<Entry>,
) {
    match value.get_ref() {
        DeValue::Table(table) => collect(table, &path, entries),
        _ => entries.push(Entry {
            path,
            key_span,
            value_span: value.span(),
        }),
    }
}

pub(super) fn read(
    text: &str,
    table: &Table,
    is_left_over: impl Fn(&OldDefault) -> bool,
) -> Reading {
    let (Ok(document), Ok(before)) = (DeTable::parse(text), text.parse::<toml::Table>()) else {
        return Reading::NotOurs;
    };
    let is_our_form = before
        .get(table.form_key)
        .is_none_or(|form| form.as_integer() == Some(table.form));
    if !is_our_form {
        return Reading::NotOurs;
    }
    let mut entries = Vec::new();
    collect(document.get_ref(), &[], &mut entries);
    entries.sort_by_key(|entry| entry.key_span.start);
    let mut edit = Edit {
        text,
        after: before.clone(),
        before,
        replacements: Vec::new(),
        changes: Vec::new(),
        reasons: Vec::new(),
    };
    for entry in &entries {
        edit.look_at(entry, table, &is_left_over);
    }
    edit.finish()
}

fn parent_of<'a>(table: &'a mut toml::Table, path: &[String]) -> Option<&'a mut toml::Table> {
    let (_, folders) = path.split_last()?;
    folders.iter().try_fold(table, |table, name| {
        table.get_mut(name).and_then(toml::Value::as_table_mut)
    })
}

struct Edit<'a> {
    text: &'a str,
    before: toml::Table,
    after: toml::Table,
    replacements: Vec<(Range<usize>, &'static str)>,
    changes: Vec<String>,
    reasons: Vec<String>,
}

impl Edit<'_> {
    fn look_at(
        &mut self,
        entry: &Entry,
        table: &Table,
        is_left_over: &impl Fn(&OldDefault) -> bool,
    ) {
        let line = self
            .text
            .get(..entry.key_span.start)
            .map_or(0, |above| above.matches('\n').count())
            .saturating_add(1);
        let place = format!("{} (line {line})", entry.shown());
        if let Some(gone) = table.gone_keys.iter().find(|gone| entry.is_at(gone.path)) {
            self.because(format!("gone since {}: {}", gone.gone_in, gone.why));
            match gone
                .new_key
                .filter(|new_key| !self.has_beside(entry, new_key))
            {
                Some(new_key) => {
                    self.changes.push(format!("renamed {place} to {new_key}"));
                    self.rename(entry, new_key);
                }
                None => {
                    self.changes.push(format!("removed {place}"));
                    self.remove(entry);
                }
            }
            return;
        }
        let old = table.old_defaults.iter().find(|old| {
            entry.is_at(old.path)
                && self.text.get(entry.value_span.clone()) == Some(old.old_value)
                && is_left_over(old)
        });
        if let Some(old) = old {
            self.because(old.why.to_owned());
            self.changes
                .push(format!("removed {place}, which was {}", old.old_value));
            self.remove(entry);
        }
    }

    fn because(&mut self, reason: String) {
        if !self.reasons.contains(&reason) {
            self.reasons.push(reason);
        }
    }

    fn has_beside(&mut self, entry: &Entry, new_key: &str) -> bool {
        parent_of(&mut self.before, &entry.path).is_some_and(|table| table.contains_key(new_key))
    }

    fn rename(&mut self, entry: &Entry, new_key: &'static str) {
        self.replacements.push((entry.key_span.clone(), new_key));
        if let (Some(name), Some(table)) =
            (entry.path.last(), parent_of(&mut self.after, &entry.path))
            && let Some(value) = table.remove(name)
        {
            table.insert(new_key.to_owned(), value);
        }
    }

    fn remove(&mut self, entry: &Entry) {
        if let (Some(name), Some(table)) =
            (entry.path.last(), parent_of(&mut self.after, &entry.path))
        {
            table.remove(name);
        }
        let above = self.text.get(..entry.key_span.start).unwrap_or_default();
        let below = self.text.get(entry.value_span.end..).unwrap_or_default();
        let line_start = above
            .rfind('\n')
            .map_or(0, |newline| newline.saturating_add(1));
        let lead = above.get(line_start..).unwrap_or_default();
        let is_inline = lead.contains(['{', ',']) || self.is_in_an_open_brace(above);
        let span = if !is_inline {
            let end = below.find('\n').map_or(self.text.len(), |newline| {
                entry
                    .value_span
                    .end
                    .saturating_add(newline)
                    .saturating_add(1)
            });
            line_start..end
        } else if let Some(rest) = below.trim_start().strip_prefix(',') {
            let next = rest.trim_start_matches([' ', '\t']);
            entry.key_span.start..self.text.len().saturating_sub(next.len())
        } else {
            let kept = above.trim_end();
            kept.strip_suffix(',').unwrap_or(kept).len()..entry.value_span.end
        };
        self.replacements.push((span, ""));
    }

    fn is_in_an_open_brace(&self, above: &str) -> bool {
        let start = above.rfind("\n[").unwrap_or_default();
        let block = above.get(start..).unwrap_or_default();
        block.matches('{').count() > block.matches('}').count()
    }

    fn finish(mut self) -> Reading {
        if self.replacements.is_empty() {
            return Reading::Current;
        }
        self.replacements.sort_by_key(|(span, _)| span.start);
        let mut text = String::with_capacity(self.text.len());
        let mut copied_to = 0;
        for (span, new) in &self.replacements {
            text.push_str(self.text.get(copied_to..span.start).unwrap_or_default());
            text.push_str(new);
            copied_to = span.end.max(copied_to);
        }
        text.push_str(self.text.get(copied_to..).unwrap_or_default());
        if text.parse::<toml::Table>().ok() != Some(self.after) {
            return Reading::NotOurs;
        }
        Reading::Edited(Edited {
            text,
            changes: self.changes,
            reasons: self.reasons,
        })
    }
}
