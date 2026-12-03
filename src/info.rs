//! Things on the pages that are not part of the picture: links, the contents
//! tree, comments, form fields and whether digital signatures exist. Read once
//! per document version directly from the already-opened zero-parse `hayro`
//! PDF, so even 100+ MB catalogs take milliseconds and zero extra RAM.

use crate::edit::user_to_view;
use crate::sign::decode_text;
use hayro::hayro_syntax::object::{Array, Dict, MaybeRef, Name, Number, ObjRef, Object, ObjectIdentifier};
use hayro::hayro_syntax::page::Rotation;
use hayro::hayro_syntax::xref::XRef;
use hayro::hayro_syntax::Pdf;
use lopdf::{Dictionary as LoDict, Document as LoDoc, ObjectId};
use std::collections::{HashMap, HashSet};

pub enum Target {
    /// Page index and the distance from the top of that page, in points.
    Page(usize, f32),
    Url(String),
}

pub struct Link {
    /// In viewer coordinates: points from the top-left of the page as displayed.
    pub rect: [f32; 4],
    pub target: Target,
}

pub struct Note {
    pub id: ObjectId,
    pub rect: [f32; 4],
    pub highlight: bool,
    pub text: String,
    pub author: String,
}

pub struct OutlineItem {
    pub title: String,
    pub level: usize,
    pub page: Option<usize>,
    pub y: f32,
}

pub enum WidgetKind {
    Text { value: String, multiline: bool, max_len: Option<usize>, size: f32 },
    Check { on: String, checked: bool },
    Radio { on: String, checked: bool },
    /// Options are (stored value, shown text).
    Choice { value: String, options: Vec<(String, String)> },
}

pub struct Widget {
    pub id: ObjectId,
    /// The field this widget belongs to (several widgets can share one field).
    pub field: ObjectId,
    pub name: String,
    pub rect: [f32; 4],
    pub kind: WidgetKind,
}

#[derive(Default)]
pub struct PageInfo {
    pub links: Vec<Link>,
    pub notes: Vec<Note>,
    pub widgets: Vec<Widget>,
}

#[derive(Default)]
pub struct DocInfo {
    pub pages: Vec<PageInfo>,
    pub outline: Vec<OutlineItem>,
}

impl DocInfo {
    pub fn widget(&self, id: ObjectId) -> Option<&Widget> {
        self.pages.iter().flat_map(|p| p.widgets.iter()).find(|w| w.id == id)
    }

    /// Text and choice widgets in reading order, for moving on with Tab.
    pub fn next_text_widget(&self, after: ObjectId) -> Option<ObjectId> {
        let all: Vec<ObjectId> = self
            .pages
            .iter()
            .flat_map(|p| p.widgets.iter())
            .filter(|w| matches!(w.kind, WidgetKind::Text { .. }))
            .map(|w| w.id)
            .collect();
        let at = all.iter().position(|id| *id == after)?;
        all.get(at + 1).copied()
    }
}

fn to_object_id(r: ObjRef) -> ObjectId {
    (r.obj_number, r.gen_number.max(0) as u16)
}

fn resolve_ref<'a>(xref: &'a XRef, item: &MaybeRef<Object<'a>>) -> Option<Object<'a>> {
    match item {
        MaybeRef::NotRef(o) => Some(o.clone()),
        MaybeRef::Ref(r) => xref.get::<Object<'a>>((*r).into()),
    }
}

fn resolve<'a>(xref: &'a XRef, item: MaybeRef<Object<'a>>) -> Option<Object<'a>> {
    match item {
        MaybeRef::NotRef(o) => Some(o),
        MaybeRef::Ref(r) => xref.get::<Object<'a>>(r.into()),
    }
}

fn text_of_obj(o: &Object<'_>) -> String {
    match o {
        Object::String(s) => decode_text(s.as_bytes()),
        Object::Name(n) => n.as_str().to_string(),
        _ => String::new(),
    }
}

fn dict_text(d: &Dict<'_>, key: &[u8]) -> String {
    d.get::<Object<'_>>(key).map(|o| text_of_obj(&o)).unwrap_or_default()
}

fn nums_of_array(a: &Array<'_>) -> Vec<f32> {
    a.iter::<Number>().map(|n| n.as_f32()).collect()
}

/// A value from this dictionary or, failing that, from its /Parent chain.
fn inherit<'a>(dict: &Dict<'a>, key: &[u8]) -> Option<Object<'a>> {
    let mut cur = dict.clone();
    for _ in 0..32 {
        if let Some(v) = cur.get::<Object<'a>>(key) {
            return Some(v);
        }
        cur = cur.get::<Dict<'a>>(b"Parent")?;
    }
    None
}

struct Ctx<'a> {
    xref: &'a XRef,
    catalog: Option<Dict<'a>>,
    index: HashMap<ObjectIdentifier, usize>,
    boxes: Vec<([f32; 4], i64)>,
    named: Option<HashMap<Vec<u8>, Object<'a>>>,
}

impl<'a> Ctx<'a> {
    fn named_dest(&mut self, name: &[u8]) -> Option<Object<'a>> {
        if self.named.is_none() {
            self.named = Some(named_dests(self.xref, self.catalog.as_ref()));
        }
        self.named.as_ref()?.get(name).cloned()
    }
}

/// Convenience wrapper for tests: open bytes with `hayro` and extract `DocInfo`.
#[cfg(test)]
pub fn extract(bytes: &[u8], password: &str) -> Option<DocInfo> {
    let pdf = Pdf::new_with_password(bytes.to_vec(), password).ok()?;
    Some(extract_from_pdf(&pdf).0)
}

/// Extract document metadata (links, outlines, notes, form widgets) and check
/// whether any digital signature fields exist, directly from the already-opened
/// zero-parse `hayro` PDF.
pub fn extract_from_pdf(pdf: &Pdf) -> (DocInfo, bool) {
    let xref = pdf.xref();
    let catalog = xref.get::<Dict<'_>>(xref.root_id());
    let pages = pdf.pages();

    let mut index = HashMap::with_capacity(pages.len());
    let mut boxes = Vec::with_capacity(pages.len());
    for (i, page) in pages.iter().enumerate() {
        if let Some(id) = page.raw().obj_id() {
            index.insert(id, i);
        }
        let r = page.intersected_crop_box();
        let bbox = [r.x0 as f32, r.y0 as f32, r.x1 as f32, r.y1 as f32];
        let rot = match page.rotation() {
            Rotation::None => 0,
            Rotation::Horizontal => 90,
            Rotation::Flipped => 180,
            Rotation::FlippedHorizontal => 270,
        };
        boxes.push((bbox, rot));
    }

    let form_defaults = catalog.as_ref().and_then(|c| c.get::<Dict<'_>>(b"AcroForm"));
    let mut has_signatures = form_defaults.as_ref().is_some_and(|af| acroform_has_sig(xref, af));

    let mut cx = Ctx { xref, catalog: catalog.clone(), index, boxes, named: None };
    let mut info = DocInfo { pages: Vec::with_capacity(pages.len()), outline: Vec::new() };

    for (i, page) in pages.iter().enumerate() {
        let mut pi = PageInfo::default();
        if let Some(list) = page.raw().get::<Array<'_>>(b"Annots") {
            let (bbox, rot) = cx.boxes[i];
            for entry in list.raw_iter() {
                let id_ref = entry.as_obj_ref();
                let Some(Object::Dict(a)) = resolve(xref, entry) else { continue };
                // Hidden annotations are not shown and not acted on.
                if a.get::<i64>(b"F").is_some_and(|f| f & 2 != 0) {
                    // Still detect invisible digital signature widgets.
                    if !has_signatures && is_sig_widget(&a) {
                        has_signatures = true;
                    }
                    continue;
                }
                let Some(rect_arr) = a.get::<Array<'_>>(b"Rect") else {
                    if !has_signatures && is_sig_widget(&a) {
                        has_signatures = true;
                    }
                    continue;
                };
                let r = nums_of_array(&rect_arr);
                if r.len() != 4 {
                    continue;
                }
                let (ax, ay) = user_to_view(bbox, rot, r[0], r[1]);
                let (bx, by) = user_to_view(bbox, rot, r[2], r[3]);
                let rect = [ax.min(bx), ay.min(by), ax.max(bx), ay.max(by)];
                let subtype = a.get::<Name<'_>>(b"Subtype");
                let st = subtype.as_ref().map(|n| n.as_str()).unwrap_or("");
                match st {
                    "Link" => {
                        if let Some(target) = link_target(&mut cx, &a) {
                            pi.links.push(Link { rect, target });
                        }
                    }
                    "Widget" => {
                        if !has_signatures && is_sig_widget(&a) {
                            has_signatures = true;
                        }
                        if let Some(obj_ref) = id_ref {
                            if let Some(w) = widget(to_object_id(obj_ref), &a, rect, form_defaults.as_ref()) {
                                pi.widgets.push(w);
                            }
                        }
                    }
                    "Popup" => {}
                    _ => {
                        let text = dict_text(&a, b"Contents");
                        let highlight = st == "Highlight";
                        if let Some(obj_ref) = id_ref {
                            if highlight || st == "Text" || !text.trim().is_empty() {
                                let author = dict_text(&a, b"T");
                                pi.notes.push(Note { id: to_object_id(obj_ref), rect, highlight, text, author });
                            }
                        }
                    }
                }
            }
        }
        info.pages.push(pi);
    }

    if let Some(outlines) = catalog.as_ref().and_then(|c| c.get::<Dict<'_>>(b"Outlines")) {
        if let Some(first) = outlines.get_raw::<Object<'_>>(b"First") {
            let mut seen = HashSet::new();
            outline(&mut cx, first, 0, &mut seen, &mut info.outline);
        }
    }

    (info, has_signatures)
}

fn is_sig_widget(d: &Dict<'_>) -> bool {
    if let Some(Object::Name(ft)) = inherit(d, b"FT") {
        if ft.as_str() == "Sig" {
            return true;
        }
    }
    false
}

fn acroform_has_sig(xref: &XRef, af: &Dict<'_>) -> bool {
    if af.get::<i64>(b"SigFlags").is_some_and(|f| f & 1 != 0) {
        return true;
    }
    if let Some(fields) = af.get::<Array<'_>>(b"Fields") {
        let mut seen = HashSet::new();
        if fields_have_sig(xref, &fields, 0, &mut seen) {
            return true;
        }
    }
    false
}

fn fields_have_sig(xref: &XRef, list: &Array<'_>, depth: usize, seen: &mut HashSet<ObjectIdentifier>) -> bool {
    if depth > 8 {
        return false;
    }
    for entry in list.raw_iter() {
        if let Some(r) = entry.as_obj_ref() {
            if !seen.insert(r.into()) {
                continue;
            }
        }
        let Some(Object::Dict(d)) = resolve(xref, entry) else { continue };
        if d.get::<Name<'_>>(b"FT").is_some_and(|n| n.as_str() == "Sig") {
            return true;
        }
        if let Some(v) = d.get::<Dict<'_>>(b"V") {
            if v.contains_key(b"ByteRange") || v.get::<Name<'_>>(b"Type").is_some_and(|n| n.as_str() == "Sig") {
                return true;
            }
        }
        if let Some(kids) = d.get::<Array<'_>>(b"Kids") {
            if fields_have_sig(xref, &kids, depth + 1, seen) {
                return true;
            }
        }
    }
    false
}

fn outline<'a>(
    cx: &mut Ctx<'a>,
    first: MaybeRef<Object<'a>>,
    level: usize,
    seen: &mut HashSet<ObjectIdentifier>,
    out: &mut Vec<OutlineItem>,
) {
    let mut next = Some(first);
    while let Some(o) = next {
        if level > 24 || out.len() > 20_000 {
            return;
        }
        if let Some(r) = o.as_obj_ref() {
            if !seen.insert(r.into()) {
                return;
            }
        }
        let Some(Object::Dict(item)) = resolve(cx.xref, o) else { return };
        let title = dict_text(&item, b"Title");
        let dest = item
            .get::<Object<'a>>(b"Dest")
            .and_then(|d| resolve_dest(cx, d, 0))
            .or_else(|| {
                item.get::<Dict<'a>>(b"A")
                    .and_then(|a| a.get::<Object<'a>>(b"D"))
                    .and_then(|d| resolve_dest(cx, d, 0))
            });
        out.push(OutlineItem {
            title: title.replace(['\r', '\n'], " ").trim().to_string(),
            level,
            page: dest.map(|d| d.0),
            y: dest.map_or(0.0, |d| d.1),
        });
        if let Some(child) = item.get_raw::<Object<'a>>(b"First") {
            outline(cx, child, level + 1, seen, out);
        }
        next = item.get_raw::<Object<'a>>(b"Next");
    }
}

fn link_target<'a>(cx: &mut Ctx<'a>, a: &Dict<'a>) -> Option<Target> {
    if let Some(dest) = a.get::<Object<'a>>(b"Dest") {
        return resolve_dest(cx, dest, 0).map(|(p, y)| Target::Page(p, y));
    }
    let action = a.get::<Dict<'a>>(b"A")?;
    let s = action.get::<Name<'a>>(b"S")?;
    match s.as_str() {
        "URI" => {
            let url = dict_text(&action, b"URI");
            (!url.trim().is_empty()).then(|| Target::Url(url.trim().to_string()))
        }
        "GoTo" => resolve_dest(cx, action.get::<Object<'a>>(b"D")?, 0).map(|(p, y)| Target::Page(p, y)),
        _ => None,
    }
}

/// Turn a destination (an array, or the name of one) into a page and a height on it.
fn resolve_dest<'a>(cx: &mut Ctx<'a>, dest: Object<'a>, depth: usize) -> Option<(usize, f32)> {
    if depth > 4 {
        return None;
    }
    match dest {
        Object::String(name) => {
            let target = cx.named_dest(name.as_bytes())?;
            resolve_dest(cx, target, depth + 1)
        }
        Object::Name(name) => {
            let target = cx.named_dest(name.as_str().as_bytes())?;
            resolve_dest(cx, target, depth + 1)
        }
        Object::Dict(d) => resolve_dest(cx, d.get::<Object<'a>>(b"D")?, depth + 1),
        Object::Array(a) => {
            let items: Vec<MaybeRef<Object<'a>>> = a.raw_iter().collect();
            let first = items.first()?;
            let page = match first {
                MaybeRef::Ref(r) => *cx.index.get(&(*r).into())?,
                MaybeRef::NotRef(Object::Number(n)) => n.as_i64().max(0) as usize,
                _ => return None,
            };
            let (bbox, rot) = *cx.boxes.get(page)?;
            let kind = items
                .get(1)
                .and_then(|o| resolve_ref(cx.xref, o))
                .and_then(|o| match o {
                    Object::Name(n) => Some(n.as_str().to_string()),
                    _ => None,
                })
                .unwrap_or_else(|| "Fit".to_string());
            let value = |i: usize| {
                items.get(i).and_then(|o| resolve_ref(cx.xref, o)).and_then(|o| match o {
                    Object::Number(n) => Some(n.as_f32()),
                    _ => None,
                })
            };
            let (left, top) = match kind.as_str() {
                "XYZ" => (value(2), value(3)),
                "FitH" | "FitBH" => (None, value(2)),
                "FitR" => (value(2), value(5)),
                _ => (None, None),
            };
            let y = match top {
                Some(top) => user_to_view(bbox, rot, left.unwrap_or(bbox[0]), top).1.max(0.0),
                None => 0.0,
            };
            Some((page, y))
        }
        _ => None,
    }
}

fn named_dests<'a>(xref: &'a XRef, catalog: Option<&Dict<'a>>) -> HashMap<Vec<u8>, Object<'a>> {
    let mut out = HashMap::new();
    let Some(cat) = catalog else { return out };
    if let Some(d) = cat.get::<Dict<'a>>(b"Dests") {
        for (k, v) in d.entries() {
            if let Some(val) = resolve(xref, v) {
                out.insert(k.as_str().as_bytes().to_vec(), val);
            }
        }
    }
    if let Some(names) = cat.get::<Dict<'a>>(b"Names") {
        if let Some(tree) = names.get_raw::<Object<'a>>(b"Dests") {
            let mut seen = HashSet::new();
            name_tree(xref, tree, 0, &mut seen, &mut out);
        }
    }
    out
}

fn name_tree<'a>(
    xref: &'a XRef,
    node: MaybeRef<Object<'a>>,
    depth: usize,
    seen: &mut HashSet<ObjectIdentifier>,
    out: &mut HashMap<Vec<u8>, Object<'a>>,
) {
    if depth > 32 {
        return;
    }
    if let Some(r) = node.as_obj_ref() {
        if !seen.insert(r.into()) {
            return;
        }
    }
    let Some(Object::Dict(d)) = resolve(xref, node) else { return };
    if let Some(names) = d.get::<Array<'a>>(b"Names") {
        let mut iter = names.raw_iter();
        while let (Some(key), Some(val)) = (iter.next(), iter.next()) {
            if let (Some(Object::String(k)), Some(v)) = (resolve(xref, key), resolve(xref, val)) {
                out.insert(k.as_bytes().to_vec(), v);
            }
        }
    }
    if let Some(kids) = d.get::<Array<'a>>(b"Kids") {
        for kid in kids.raw_iter() {
            name_tree(xref, kid, depth + 1, seen, out);
        }
    }
}

fn hayro_on_state(widget: &Dict<'_>) -> Option<String> {
    let ap = widget.get::<Dict<'_>>(b"AP")?;
    let normal = ap.get::<Dict<'_>>(b"N")?;
    let found = normal
        .keys()
        .find(|k| k.as_str() != "Off")
        .map(|k| k.as_str().to_string());
    found
}

fn widget(id: ObjectId, w: &Dict<'_>, rect: [f32; 4], defaults: Option<&Dict<'_>>) -> Option<Widget> {
    let kind_name = match inherit(w, b"FT")? {
        Object::Name(n) => n.as_str().to_string(),
        _ => return None,
    };
    let flags = match inherit(w, b"Ff") {
        Some(Object::Number(n)) => n.as_i64(),
        _ => 0,
    };
    if flags & 1 != 0 {
        return None; // read-only
    }
    // The field is the nearest dictionary with a name; a widget without one belongs to its parent.
    let mut field = id;
    let mut cur = w.clone();
    let mut names = Vec::new();
    for _ in 0..32 {
        if cur.contains_key(b"T") {
            names.push(dict_text(&cur, b"T"));
        }
        let Some(parent_ref) = cur.get_ref(b"Parent") else { break };
        if !cur.contains_key(b"T") {
            field = to_object_id(parent_ref);
        }
        let Some(p) = cur.get::<Dict<'_>>(b"Parent") else { break };
        cur = p;
    }
    names.reverse();
    let value = inherit(w, b"V");
    let value_text = |v: Option<&Object<'_>>| match v {
        Some(Object::Array(a)) => a.iter::<Object<'_>>().next().map(|f| text_of_obj(&f)).unwrap_or_default(),
        Some(o) => text_of_obj(o),
        None => String::new(),
    };

    let kind = match kind_name.as_str() {
        "Tx" => {
            if flags & (1 << 13) != 0 {
                return None; // password field
            }
            let da = inherit(w, b"DA")
                .or_else(|| defaults.and_then(|d| d.get::<Object<'_>>(b"DA")))
                .map(|o| text_of_obj(&o))
                .unwrap_or_default();
            let max_len = match inherit(w, b"MaxLen") {
                Some(Object::Number(n)) => {
                    let m = n.as_i64();
                    (m > 0).then_some(m as usize)
                }
                _ => None,
            };
            WidgetKind::Text {
                value: value_text(value.as_ref()),
                multiline: flags & (1 << 12) != 0,
                max_len,
                size: da_size(&da),
            }
        }
        "Btn" => {
            if flags & (1 << 16) != 0 {
                return None; // push button
            }
            let on = hayro_on_state(w)?;
            let state = if w.contains_key(b"AS") {
                dict_text(w, b"AS")
            } else {
                value_text(value.as_ref())
            };
            let checked = state == on;
            if flags & (1 << 15) != 0 {
                WidgetKind::Radio { on, checked }
            } else {
                WidgetKind::Check { on, checked }
            }
        }
        "Ch" => {
            let mut options = Vec::new();
            if let Some(Object::Array(list)) = inherit(w, b"Opt") {
                for o in list.iter::<Object<'_>>() {
                    match o {
                        Object::Array(pair) => {
                            let items: Vec<Object<'_>> = pair.iter::<Object<'_>>().take(2).collect();
                            if items.len() >= 2 {
                                options.push((text_of_obj(&items[0]), text_of_obj(&items[1])));
                            } else if let Some(first) = items.first() {
                                let t = text_of_obj(first);
                                options.push((t.clone(), t));
                            }
                        }
                        other => {
                            let t = text_of_obj(&other);
                            options.push((t.clone(), t));
                        }
                    }
                }
            }
            WidgetKind::Choice { value: value_text(value.as_ref()), options }
        }
        _ => return None,
    };
    Some(Widget { id, field, name: names.join("."), rect, kind })
}

/// The name of a checkbox or radio button's "on" appearance (used by `edit.rs` when saving forms).
pub(crate) fn on_state(doc: &LoDoc, widget: &LoDict) -> Option<String> {
    fn deref<'a>(doc: &'a LoDoc, o: &'a lopdf::Object) -> &'a lopdf::Object {
        doc.dereference(o).map(|(_, o)| o).unwrap_or(o)
    }
    let ap = deref(doc, widget.get(b"AP").ok()?).as_dict().ok()?;
    let normal = deref(doc, ap.get(b"N").ok()?).as_dict().ok()?;
    normal.iter().map(|(k, _)| k).find(|k| k.as_slice() != b"Off").map(|k| String::from_utf8_lossy(k).to_string())
}

/// The font size in a default appearance string such as `/Helv 10 Tf 0 g` (0 = automatic).
pub(crate) fn da_size(da: &str) -> f32 {
    let parts: Vec<&str> = da.split_whitespace().collect();
    parts.iter().position(|p| *p == "Tf").and_then(|i| i.checked_sub(1)).and_then(|i| parts[i].parse::<f32>().ok()).unwrap_or(0.0)
}
