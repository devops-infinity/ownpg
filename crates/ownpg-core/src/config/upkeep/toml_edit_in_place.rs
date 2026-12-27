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
    let (Some(entries), Ok(before)) = (entries_in(text), text.parse::<toml::Table>()) else {
        return Reading::NotOurs;
    };
    let is_our_form = before
        .get(table.form_key)
        .is_none_or(|form| form.as_integer() == Some(table.form));
    if !is_our_form {
        return Reading::NotOurs;
    }
    let mut edit = Edit::of(text, before);
    for entry in &entries {
        edit.look_at(entry, table, &is_left_over);
    }
    edit.finish()
}

fn entries_in(text: &str) -> Option<Vec<Entry>> {
    let document = DeTable::parse(text).ok()?;
    let mut entries = Vec::new();
    collect(document.get_ref(), &[], &mut entries);
    entries.sort_by_key(|entry| entry.key_span.start);
    Some(entries)
}

pub(in crate::config) fn set_keys(
    text: &str,
    folder: &[&str],
    changes: &[(&str, Option<bool>)],
) -> Option<String> {
    changes
        .iter()
        .try_fold(text.to_owned(), |text, (key, wanted)| {
            let path: Vec<String> = folder
                .iter()
                .chain([key])
                .map(|name| (*name).to_owned())
                .collect();
            match wanted {
                Some(is_on) => with_key(&text, &path, *is_on),
                None => without_key(&text, &path),
            }
        })
}

fn without_key(text: &str, path: &[String]) -> Option<String> {
    let entries = entries_in(text)?;
    let Some(entry) = entries.iter().find(|entry| entry.path == path) else {
        return Some(text.to_owned());
    };
    let mut edit = Edit::of(text, text.parse().ok()?);
    edit.remove(entry);
    match edit.finish() {
        Reading::Edited(edited) => Some(edited.text),
        Reading::Current | Reading::NotOurs => None,
    }
}

fn with_key(text: &str, path: &[String], is_on: bool) -> Option<String> {
    let (key, folder) = path.split_last()?;
    let entries = entries_in(text)?;
    let mut after: toml::Table = text.parse().ok()?;
    parent_of(&mut after, path)?.insert(key.clone(), toml::Value::Boolean(is_on));
    let drafts = match entries.iter().find(|entry| entry.path == path) {
        Some(entry) => vec![put(text, entry.value_span.clone(), &is_on.to_string())],
        None => drafts_with_a_new_line(text, &entries, folder, &format!("{key} = {is_on}")),
    };
    drafts
        .into_iter()
        .flatten()
        .find(|draft| draft.parse::<toml::Table>().is_ok_and(|read| read == after))
}

fn put(text: &str, place: Range<usize>, new: &str) -> Option<String> {
    Some(format!(
        "{}{new}{}",
        text.get(..place.start)?,
        text.get(place.end..)?
    ))
}

fn drafts_with_a_new_line(
    text: &str,
    entries: &[Entry],
    folder: &[String],
    line: &str,
) -> Vec<Option<String>> {
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut drafts = Vec::new();
    let neighbor = entries.iter().rfind(|entry| {
        entry
            .path
            .split_last()
            .is_some_and(|(_, place)| place == folder)
    });
    if let Some(neighbor) = neighbor {
        drafts.push(beside(text, neighbor, line, newline));
    }
    let mut end = 0_usize;
    for header in text.split_inclusive('\n') {
        end = end.saturating_add(header.len());
        if leads_to(header, folder) {
            drafts.push(below(text, end, line, newline));
        }
    }
    let names: Vec<String> = folder.iter().map(|name| key_name(name)).collect();
    let table = format!("{newline}[{}]{newline}{line}", names.join("."));
    drafts.push(below(text, text.len(), &table, newline));
    drafts
}

fn below(text: &str, end: usize, line: &str, newline: &str) -> Option<String> {
    let above = text.get(..end)?;
    let gap = if above.is_empty() || above.ends_with('\n') {
        ""
    } else {
        newline
    };
    put(text, end..end, &format!("{gap}{line}{newline}"))
}

fn beside(text: &str, neighbor: &Entry, line: &str, newline: &str) -> Option<String> {
    let above = text.get(..neighbor.key_span.start)?;
    let start = above
        .rfind(['\n', '{', ','])
        .map_or(0, |place| place.saturating_add(1));
    let lead = above.get(start..)?;
    let end = neighbor.value_span.end;
    if is_inline(above) {
        return put(text, end..end, &format!(", {}{line}", lead.trim_start()));
    }
    let rest = text.get(end..)?;
    let line_end = rest.find('\n').map_or(text.len(), |place| {
        end.saturating_add(place).saturating_add(1)
    });
    below(text, line_end, &format!("{lead}{line}"), newline)
}

fn leads_to(header: &str, folder: &[String]) -> bool {
    let header = header.trim();
    let wanted = folder.iter().rev().fold(toml::Table::new(), |inner, name| {
        toml::Table::from_iter([(name.clone(), toml::Value::Table(inner))])
    });
    header.starts_with('[')
        && header
            .parse::<toml::Table>()
            .is_ok_and(|table| table == wanted)
}

fn key_name(name: &str) -> String {
    let is_bare = !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
    if is_bare {
        name.to_owned()
    } else {
        toml::Value::String(name.to_owned()).to_string()
    }
}

fn is_inline(above: &str) -> bool {
    let line_start = above
        .rfind('\n')
        .map_or(0, |newline| newline.saturating_add(1));
    let lead = above.get(line_start..).unwrap_or_default();
    let block_start = above.rfind("\n[").unwrap_or_default();
    let block = above.get(block_start..).unwrap_or_default();
    lead.contains(['{', ',']) || block.matches('{').count() > block.matches('}').count()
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

impl<'a> Edit<'a> {
    fn of(text: &'a str, before: toml::Table) -> Self {
        Self {
            text,
            after: before.clone(),
            before,
            replacements: Vec::new(),
            changes: Vec::new(),
            reasons: Vec::new(),
        }
    }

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
        let span = if !is_inline(above) {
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
