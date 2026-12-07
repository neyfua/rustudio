//! Native Rust StyleSheet selector parser and matcher for `gui_input.rs`.
//!
//! Replaces the per-restyle Lua `style_index` + `by_tag`/`by_name`/`by_cls` +
//! `steps_match` loop: walks a StyleLink root once in pure Rust without creating
//! per-node Lua tables/strings, matches every active rule in integer node
//! indices, and returns only matched Instances for rules that actually apply
//! properties (or pseudo-element hosts).

use std::cell::RefCell;
use std::rc::Rc;

use mlua::{Lua, Table, Value};
use rbx_dom_weak::types::{Ref, Tags, Variant};
use rbx_dom_weak::{ustr, Ustr};
use rustc_hash::{FxHashMap, FxHashSet};
use rustudio_core::doc::{self, Document};

use crate::runtime::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rel {
    Desc,
    Child,
    Self_,
    Pseudo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GuiStateMatch {
    Hover,
    Press,
    Focus,
    NonInteractable,
    Idle,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Step {
    pub rel: Rel,
    pub class: Option<Ustr>,
    pub name: Option<Ustr>,
    pub tags: Vec<Ustr>,
    pub states: Vec<GuiStateMatch>,
}

fn parse_state(s: &str) -> GuiStateMatch {
    if s.eq_ignore_ascii_case("hover") {
        GuiStateMatch::Hover
    } else if s.eq_ignore_ascii_case("press") {
        GuiStateMatch::Press
    } else if s.eq_ignore_ascii_case("focus") {
        GuiStateMatch::Focus
    } else if s.eq_ignore_ascii_case("noninteractable") {
        GuiStateMatch::NonInteractable
    } else if s.eq_ignore_ascii_case("idle") {
        GuiStateMatch::Idle
    } else {
        GuiStateMatch::Other
    }
}

/// Parses a Roblox StyleRule Selector string ("A, B", ">", "::", "&",
/// ClassName, .tag, #Name, :state) identically to `gui_input.luau`'s
/// `parse_selector`.
pub(crate) fn parse_selector(s: &str) -> Vec<Vec<Step>> {
    let mut alts = Vec::new();
    for alt_raw in s.split(',') {
        let mut steps = Vec::new();
        let mut rel = Rel::Desc;
        // Expand `::` and `>` with surrounding spaces, matching Luau's gsub
        // without corrupting multi-byte UTF-8 characters.
        let expanded = alt_raw.replace("::", " :: ").replace('>', " > ");
        for tok in expanded.split_ascii_whitespace() {
            match tok {
                ">" => rel = Rel::Child,
                "::" => rel = Rel::Pseudo,
                "&" => rel = Rel::Self_,
                _ => {
                    let mut step_rel = rel;
                    let mut rest = tok;
                    if let Some(stripped) = rest.strip_prefix('&') {
                        step_rel = Rel::Self_;
                        rest = stripped;
                    }
                    let mut class = None;
                    let rb = rest.as_bytes();
                    if !rb.is_empty() && (rb[0].is_ascii_alphabetic() || rb[0] == b'_') {
                        let mut end = 1;
                        while end < rb.len() && (rb[end].is_ascii_alphanumeric() || rb[end] == b'_') {
                            end += 1;
                        }
                        class = Some(ustr(&rest[..end]));
                        rest = &rest[end..];
                    }
                    let mut name = None;
                    let mut tags = Vec::new();
                    let mut states = Vec::new();
                    let rb = rest.as_bytes();
                    let mut k = 0;
                    while k < rb.len() {
                        let kind = rb[k];
                        if matches!(kind, b'.' | b'#' | b':') {
                            let start = k + 1;
                            let mut end = start;
                            while end < rb.len()
                                && (rb[end].is_ascii_alphanumeric() || rb[end] == b'_' || rb[end] == b'-')
                            {
                                end += 1;
                            }
                            if end > start {
                                let part = &rest[start..end];
                                match kind {
                                    b'.' => tags.push(ustr(part)),
                                    b'#' => name = Some(ustr(part)),
                                    b':' => states.push(parse_state(part)),
                                    _ => {}
                                }
                                k = end;
                                continue;
                            }
                        }
                        k += 1;
                    }
                    steps.push(Step { rel: step_rel, class, name, tags, states });
                    rel = Rel::Desc;
                }
            }
        }
        if !steps.is_empty() {
            alts.push(steps);
        }
    }
    alts
}

thread_local! {
    static SELECTOR_CACHE: RefCell<FxHashMap<String, Rc<Vec<Vec<Step>>>>> = RefCell::new(FxHashMap::default());
}

/// Parsed selector, shared: every StyleLink pass over every restyle reads
/// the same few dozen selectors, so they are parsed once per string.
fn cached_selector(s: &str) -> Rc<Vec<Vec<Step>>> {
    SELECTOR_CACHE.with(|c| {
        if let Some(parsed) = c.borrow().get(s) {
            return parsed.clone();
        }
        let parsed = Rc::new(parse_selector(s));
        c.borrow_mut().insert(s.to_string(), parsed.clone());
        parsed
    })
}

pub(crate) fn skip_non_ui_class(cls: &str) -> bool {
    matches!(
        cls,
        "CorePackages" | "ModuleScript" | "LocalScript" | "Script" | "LocalizationTable"
    )
}

struct StyleNode {
    r: Ref,
    class: Ustr,
    name: Ustr,
    parent: Ref,
    tags: Vec<Ustr>,
}

struct RootIndex<'a> {
    d: &'a Document,
    root: Ref,
    root_parent: Ref,
    nodes: Vec<StyleNode>,
    ref_to_idx: FxHashMap<Ref, usize>,
    by_name: FxHashMap<Ustr, Vec<usize>>,
    by_tag: FxHashMap<Ustr, Vec<usize>>,
    by_class: FxHashMap<Ustr, Vec<usize>>,
    class_cands: FxHashMap<Ustr, Vec<usize>>,
    isa_cache: FxHashMap<(Ustr, Ustr), bool>,
    hovered: FxHashSet<Ref>,
    pressed: Option<Ref>,
    focused: FxHashSet<Ref>,
}

impl<'a> RootIndex<'a> {
    /// Indexes the styleable nodes of the subtrees at `tops` (the root's
    /// whole tree when `tops` is `[root]`); selectors still see `root` and
    /// every ancestor up to it through the document.
    fn build(
        d: &'a Document,
        root: Ref,
        tops: &[Ref],
        hovered: FxHashSet<Ref>,
        pressed: Option<Ref>,
        focused: FxHashSet<Ref>,
    ) -> Self {
        let root_parent = d.dom.get_by_ref(root).map_or(Ref::none(), |i| i.parent());
        let mut nodes = Vec::new();
        let mut ref_to_idx = FxHashMap::default();
        let mut by_name: FxHashMap<Ustr, Vec<usize>> = FxHashMap::default();
        let mut by_tag: FxHashMap<Ustr, Vec<usize>> = FxHashMap::default();
        let mut by_class: FxHashMap<Ustr, Vec<usize>> = FxHashMap::default();
        let mut isa_cache: FxHashMap<(Ustr, Ustr), bool> = FxHashMap::default();
        let k_tags = ustr("Tags");
        let k_gui = ustr("GuiBase2d");
        let k_ui = ustr("UIBase");

        let mut stack: Vec<Ref> = tops.iter().rev().copied().collect();
        while let Some(r) = stack.pop() {
            let Some(inst) = d.dom.get_by_ref(r) else { continue };
            let cls = inst.class;
            if skip_non_ui_class(cls.as_str()) {
                continue;
            }
            let is_styleable = *isa_cache
                .entry((cls, k_gui))
                .or_insert_with(|| doc::is_a(cls.as_str(), "GuiBase2d"))
                || *isa_cache
                    .entry((cls, k_ui))
                    .or_insert_with(|| doc::is_a(cls.as_str(), "UIBase"));
            if is_styleable {
                let idx = nodes.len();
                let name = ustr(&inst.name);
                let tags: Vec<Ustr> = match inst.properties.get(&k_tags) {
                    Some(Variant::Tags(t)) => t.iter().map(ustr).collect(),
                    Some(Variant::BinaryString(b)) => Tags::decode(b.as_ref())
                        .map(|t| t.iter().map(ustr).collect())
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };
                by_name.entry(name).or_default().push(idx);
                by_class.entry(cls).or_default().push(idx);
                for &t in &tags {
                    by_tag.entry(t).or_default().push(idx);
                }
                ref_to_idx.insert(r, idx);
                nodes.push(StyleNode { r, class: cls, name, parent: inst.parent(), tags });
            }
            for &child in inst.children().iter().rev() {
                stack.push(child);
            }
        }
        Self {
            d,
            root,
            root_parent,
            nodes,
            ref_to_idx,
            by_name,
            by_tag,
            by_class,
            class_cands: FxHashMap::default(),
            isa_cache,
            hovered,
            pressed,
            focused,
        }
    }

    fn is_a(&mut self, cls: Ustr, target: Ustr) -> bool {
        if cls == target {
            return true;
        }
        *self
            .isa_cache
            .entry((cls, target))
            .or_insert_with(|| doc::is_a(cls.as_str(), target.as_str()))
    }

    fn parent_of(&self, r: Ref) -> Ref {
        if let Some(&idx) = self.ref_to_idx.get(&r) {
            self.nodes[idx].parent
        } else {
            self.d.dom.get_by_ref(r).map_or(Ref::none(), |i| i.parent())
        }
    }

    fn within(&self, r: Ref) -> bool {
        if r == self.root || self.ref_to_idx.contains_key(&r) {
            return true;
        }
        r.is_some() && self.d.is_ancestor(self.root, r)
    }

    fn gui_state(&self, r: Ref) -> GuiStateMatch {
        if matches!(self.d.prop(r, "Interactable"), Some(Variant::Bool(false))) {
            return GuiStateMatch::NonInteractable;
        }
        if self.pressed == Some(r) {
            return GuiStateMatch::Press;
        }
        if self.hovered.contains(&r) {
            return GuiStateMatch::Hover;
        }
        GuiStateMatch::Idle
    }

    fn compound_matches(&mut self, step: &Step, r: Ref) -> bool {
        let idx = self.ref_to_idx.get(&r).copied();
        let (cls, name) = match idx {
            Some(i) => (self.nodes[i].class, self.nodes[i].name),
            None => {
                let Some(inst) = self.d.dom.get_by_ref(r) else { return false };
                (inst.class, ustr(&inst.name))
            }
        };
        if let Some(target_cls) = step.class {
            if !self.is_a(cls, target_cls) {
                return false;
            }
        }
        if let Some(target_name) = step.name {
            if name != target_name {
                return false;
            }
        }
        if !step.tags.is_empty() {
            match idx {
                Some(i) => {
                    let ntags = &self.nodes[i].tags;
                    if ntags.is_empty() {
                        return false;
                    }
                    for t in &step.tags {
                        if !ntags.contains(t) {
                            return false;
                        }
                    }
                }
                None => {
                    let Some(inst) = self.d.dom.get_by_ref(r) else { return false };
                    let k_tags = ustr("Tags");
                    let has = |t: Ustr| match inst.properties.get(&k_tags) {
                        Some(Variant::Tags(ts)) => ts.iter().any(|x| x == t.as_str()),
                        Some(Variant::BinaryString(b)) => {
                            Tags::decode(b.as_ref()).is_ok_and(|ts| ts.iter().any(|x| x == t.as_str()))
                        }
                        _ => false,
                    };
                    for &t in &step.tags {
                        if !has(t) {
                            return false;
                        }
                    }
                }
            }
        }
        if !step.states.is_empty() {
            let k_gui_obj = ustr("GuiObject");
            if !self.is_a(cls, k_gui_obj) {
                return false;
            }
            let st = self.gui_state(r);
            for &want in &step.states {
                if want == GuiStateMatch::Focus {
                    if !self.focused.contains(&r) {
                        return false;
                    }
                } else if want != st {
                    return false;
                }
            }
        }
        true
    }

    fn steps_match(&mut self, steps: &[Step], r: Ref, scopes: Option<&FxHashSet<Ref>>) -> bool {
        fn from(
            this: &mut RootIndex<'_>,
            steps: &[Step],
            i: usize,
            node: Ref,
            scopes: Option<&FxHashSet<Ref>>,
        ) -> bool {
            let c = &steps[i];
            if !this.compound_matches(c, node) {
                return false;
            }
            if i == 0 {
                if let Some(sc) = scopes {
                    return match c.rel {
                        Rel::Self_ => sc.contains(&node),
                        Rel::Child => {
                            let p = this.parent_of(node);
                            p.is_some() && sc.contains(&p)
                        }
                        Rel::Desc | Rel::Pseudo => {
                            let mut p = this.parent_of(node);
                            while p.is_some() && p != this.root_parent {
                                if sc.contains(&p) {
                                    return true;
                                }
                                p = this.parent_of(p);
                            }
                            false
                        }
                    };
                }
                if c.rel == Rel::Child {
                    return this.parent_of(node) == this.root;
                }
                return this.within(node);
            }
            let mut p = this.parent_of(node);
            if c.rel == Rel::Child {
                return p.is_some() && from(this, steps, i - 1, p, scopes);
            }
            while p.is_some() && this.within(p) {
                if from(this, steps, i - 1, p, scopes) {
                    return true;
                }
                p = this.parent_of(p);
            }
            false
        }
        !steps.is_empty() && from(self, steps, steps.len() - 1, r, scopes)
    }

    /// Returns candidate node indices for the rightmost compound `step`, or
    /// `None` when no node can match, or `Some(Err(()))` meaning scan all nodes.
    fn candidates_for(&mut self, step: &Step) -> Option<Result<Vec<usize>, ()>> {
        if let Some(name) = step.name {
            return self.by_name.get(&name).map(|v| Ok(v.clone()));
        }
        if !step.tags.is_empty() {
            let mut best: Option<&Vec<usize>> = None;
            for t in &step.tags {
                let list = self.by_tag.get(t)?;
                if best.is_none_or(|b| list.len() < b.len()) {
                    best = Some(list);
                }
            }
            return best.map(|v| Ok(v.clone()));
        }
        if let Some(cls) = step.class {
            if let Some(cached) = self.class_cands.get(&cls) {
                return if cached.is_empty() { None } else { Some(Ok(cached.clone())) };
            }
            let classes: Vec<Ustr> = self.by_class.keys().copied().collect();
            let mut out = Vec::new();
            for c in classes {
                if self.is_a(c, cls) {
                    if let Some(list) = self.by_class.get(&c) {
                        out.extend_from_slice(list);
                    }
                }
            }
            let empty = out.is_empty();
            self.class_cands.insert(cls, out.clone());
            return if empty { None } else { Some(Ok(out)) };
        }
        if self.nodes.is_empty() {
            None
        } else {
            Some(Err(()))
        }
    }
}

struct RuleSpec {
    /// `None` for an empty selector (the rule matches nothing itself).
    alts: Option<Rc<Vec<Vec<Step>>>>,
    parent_idx: Option<usize>, // 0-based
    active: bool,
    emit: bool,
}

/// `rules_tbl`: 1-based sequence of `{ sel, parent, active, emit }`.
fn read_specs(rules_tbl: &Table) -> mlua::Result<Vec<RuleSpec>> {
    let rule_count = rules_tbl.raw_len();
    let mut specs = Vec::with_capacity(rule_count);
    for i in 1..=rule_count {
        let rt: Table = rules_tbl.raw_get(i)?;
        let sel: Option<mlua::String> = rt.raw_get("sel").unwrap_or(None);
        let alts = match &sel {
            Some(s) => {
                let s = s.to_str()?;
                (!s.is_empty()).then(|| cached_selector(&s))
            }
            None => None,
        };
        let parent_1: Option<usize> = rt.raw_get("parent").ok();
        specs.push(RuleSpec {
            alts,
            parent_idx: parent_1.and_then(|p| p.checked_sub(1)),
            active: rt.raw_get("active").unwrap_or(true),
            emit: rt.raw_get("emit").unwrap_or(false),
        });
    }
    Ok(specs)
}

/// Pseudo-element hosts: host → `(pseudo ClassName, rules, ascending)`.
type Pseudos = FxHashMap<Ref, Vec<(Ustr, Vec<u32>)>>;

/// Matches every active rule against the nodes `idx` indexed, in rule order
/// (a nested rule after its parent, whose matches are its scopes). `scopes`
/// holds each rule's matches outside `idx` already (none in a full match);
/// the matches found here are added to it, to `nodes` (node → rules) and to
/// `pseudo`.
fn match_into(
    idx: &mut RootIndex<'_>,
    specs: &[RuleSpec],
    scopes: &mut [FxHashSet<Ref>],
    nodes: &mut FxHashMap<Ref, Vec<u32>>,
    pseudo: &mut Pseudos,
) {
    let k_gui_base = ustr("GuiBase2d");
    let mut hits: Vec<Ref> = Vec::new();
    let mut phits: Vec<(Ref, Ustr)> = Vec::new();
    for (ri, spec) in specs.iter().enumerate() {
        if !spec.active {
            continue;
        }
        let Some(alts) = &spec.alts else { continue };
        let (before, rest) = scopes.split_at_mut(ri);
        let parent_scopes = match spec.parent_idx {
            Some(pi) if before[pi].is_empty() => continue,
            Some(pi) => Some(&before[pi]),
            None => None,
        };
        let mine = &mut rest[0];
        hits.clear();
        phits.clear();
        for alt in alts.iter() {
            let Some(last) = alt.last() else { continue };
            if last.rel == Rel::Pseudo {
                let Some(pcls) = last.class else { continue };
                if alt.len() == 1 {
                    if let Some(sc) = parent_scopes {
                        for ni in 0..idx.nodes.len() {
                            let (r, cls) = (idx.nodes[ni].r, idx.nodes[ni].class);
                            if sc.contains(&r) && idx.is_a(cls, k_gui_base) {
                                phits.push((r, pcls));
                            }
                        }
                    }
                } else {
                    let prefix = &alt[..alt.len() - 1];
                    let list = match idx.candidates_for(prefix.last().unwrap()) {
                        None => continue,
                        Some(Ok(list)) => list,
                        Some(Err(())) => (0..idx.nodes.len()).collect(),
                    };
                    for ni in list {
                        let (r, cls) = (idx.nodes[ni].r, idx.nodes[ni].class);
                        if idx.is_a(cls, k_gui_base) && idx.steps_match(prefix, r, parent_scopes) {
                            phits.push((r, pcls));
                        }
                    }
                }
            } else {
                let list = match idx.candidates_for(last) {
                    None => continue,
                    Some(Ok(list)) => list,
                    Some(Err(())) => (0..idx.nodes.len()).collect(),
                };
                for ni in list {
                    let r = idx.nodes[ni].r;
                    if !mine.contains(&r) && idx.steps_match(alt, r, parent_scopes) {
                        mine.insert(r);
                        hits.push(r);
                    }
                }
            }
        }
        let ri = ri as u32;
        for &r in &hits {
            nodes.entry(r).or_default().push(ri);
        }
        for &(host, cls) in &phits {
            let list = pseudo.entry(host).or_default();
            match list.iter_mut().find(|e| e.0 == cls) {
                Some(e) if e.1.last() == Some(&ri) => {}
                Some(e) => e.1.push(ri),
                None => list.push((cls, vec![ri])),
            }
        }
    }
}

/// Whether `r` is `root` or under it, memoised along the way up.
fn within_root(d: &Document, root: Ref, r: Ref, memo: &mut FxHashMap<Ref, bool>) -> bool {
    let mut path = Vec::new();
    let mut cur = r;
    let found = loop {
        if cur == root {
            break true;
        }
        if let Some(&v) = memo.get(&cur) {
            break v;
        }
        let Some(inst) = d.dom.get_by_ref(cur) else { break false };
        path.push(cur);
        cur = inst.parent();
        if cur.is_none() {
            break false;
        }
    };
    for p in path {
        memo.insert(p, found);
    }
    found
}

/// One StyleLink root's matches, kept across restyles: a restyle matches
/// again only the subtrees whose matches may have changed (built, moved,
/// renamed or retagged under the root, or whose GuiState changed) and
/// reports only the nodes whose rules changed. A new state (or another
/// root) matches the whole tree.
#[derive(Default)]
pub(crate) struct LinkMatch {
    /// The root matched last (none before the first update).
    root: Option<Ref>,
    specs: Vec<RuleSpec>,
    /// Whether an active rule reads GuiState (`:hover`, `:press`, …).
    need_hover: bool,
    /// Each rule's matches (the scopes of the rules nested in it).
    scopes: Vec<FxHashSet<Ref>>,
    /// Node → every rule it matches (0-based, ascending).
    nodes: FxHashMap<Ref, Vec<u32>>,
    pseudo: Pseudos,
    hovered: FxHashSet<Ref>,
    pressed: Option<Ref>,
    focused: FxHashSet<Ref>,
}

impl mlua::UserData for LinkMatch {}

pub(crate) fn new_link_match(lua: &Lua) -> mlua::Result<mlua::AnyUserData> {
    lua.create_userdata(LinkMatch::default())
}

/// Brings one StyleLink's matches up to date (see `LinkMatch`).
/// `rules_tbl`: the sheet's rule specs, read when the state is new (a state
/// is made per sheet rules generation). `focused_list`: the focused /
/// selected Instances. `tops`: Instances under the root whose subtrees may
/// match differently since the last update (a sequence), or nil.
/// Returns `(nodes, node_rules, hosts, host_classes, host_rules, need_hover)`:
/// for each node whose property rules changed, its rules (1-based, rules
/// with properties only) or false; for each pseudo-element (host, ClassName)
/// that changed, every rule matching it, or false.
pub(crate) fn match_update(
    lua: &Lua,
    state: mlua::AnyUserData,
    root_val: Value,
    rules_tbl: Table,
    focused_list: Vec<Value>,
    tops: Value,
) -> mlua::Result<(Table, Table, Table, Table, Table, bool)> {
    let out = || lua.create_table();
    let (ch_inst, ch_rules, ph_host, ph_cls, ph_rules) = (out()?, out()?, out()?, out()?, out()?);
    let Some(root) = opt_inst(&root_val) else {
        return Ok((ch_inst, ch_rules, ph_host, ph_cls, ph_rules, false));
    };
    let mut st = state.borrow_mut::<LinkMatch>()?;
    let st = &mut *st;
    let full = st.root != Some(root);
    let focused: FxHashSet<Ref> = focused_list.iter().filter_map(opt_inst).collect();
    let (hovered, pressed) = {
        let sh = crate::gui::share();
        (sh.hovered.iter().copied().collect::<FxHashSet<_>>(), sh.pressed)
    };
    let mut tops: Vec<Ref> = match &tops {
        Value::Table(t) => t.sequence_values::<Value>().filter_map(|v| v.ok().as_ref().and_then(opt_inst)).collect(),
        _ => Vec::new(),
    };
    if !full && st.need_hover {
        tops.extend(st.hovered.symmetric_difference(&hovered).copied());
        tops.extend(st.focused.symmetric_difference(&focused).copied());
        if st.pressed != pressed {
            tops.extend(st.pressed.into_iter().chain(pressed));
        }
    }
    if !full && tops.is_empty() {
        st.hovered = hovered;
        st.pressed = pressed;
        st.focused = focused;
        return Ok((ch_inst, ch_rules, ph_host, ph_cls, ph_rules, st.need_hover));
    }
    let _scope = rustudio_core::bench::scope("input_style_match_native");
    if full {
        st.specs = read_specs(&rules_tbl)?;
        st.need_hover = st.specs.iter().any(|s| {
            s.active && s.alts.as_ref().is_some_and(|a| a.iter().flatten().any(|step| !step.states.is_empty()))
        });
    }
    // Each affected node's and host's rules before this update.
    let mut old_nodes: FxHashMap<Ref, Vec<u32>> = FxHashMap::default();
    let mut old_pseudo: Pseudos = FxHashMap::default();
    {
        let w = world(lua)?;
        let d = w.d();
        if full {
            old_nodes = std::mem::take(&mut st.nodes);
            old_pseudo = std::mem::take(&mut st.pseudo);
            st.scopes = vec![FxHashSet::default(); st.specs.len()];
            let mut idx = RootIndex::build(d, root, &[root], hovered.clone(), pressed, focused.clone());
            match_into(&mut idx, &st.specs, &mut st.scopes, &mut st.nodes, &mut st.pseudo);
        } else {
            let LinkMatch { nodes, pseudo, scopes, specs, .. } = &mut *st;
            let mut memo: FxHashMap<Ref, bool> = FxHashMap::default();
            // Nodes no longer under the root (destroyed or moved out).
            let gone: Vec<Ref> = nodes
                .keys()
                .chain(pseudo.keys())
                .copied()
                .filter(|&r| !within_root(d, root, r, &mut memo))
                .collect();
            let mut drop_node = |r: Ref, old_nodes: &mut FxHashMap<Ref, Vec<u32>>, old_pseudo: &mut Pseudos| {
                let rules = nodes.remove(&r).unwrap_or_default();
                for &ri in &rules {
                    scopes[ri as usize].remove(&r);
                }
                old_nodes.entry(r).or_insert(rules);
                let was = pseudo.remove(&r).unwrap_or_default();
                old_pseudo.entry(r).or_insert(was);
            };
            for r in gone {
                drop_node(r, &mut old_nodes, &mut old_pseudo);
            }
            // The outermost live tops under the root: their subtrees match again.
            tops.retain(|&t| within_root(d, root, t, &mut memo));
            let mut set: FxHashSet<Ref> = FxHashSet::default();
            tops.retain(|&t| set.insert(t));
            tops.retain(|&t| {
                let mut p = t;
                while p != root {
                    p = d.dom.get_by_ref(p).map_or(Ref::none(), |i| i.parent());
                    if p.is_none() {
                        break;
                    }
                    if set.contains(&p) {
                        return false;
                    }
                }
                true
            });
            if !tops.is_empty() {
                let mut idx = RootIndex::build(d, root, &tops, hovered.clone(), pressed, focused.clone());
                for n in &idx.nodes {
                    drop_node(n.r, &mut old_nodes, &mut old_pseudo);
                }
                drop(drop_node);
                match_into(&mut idx, specs, scopes, nodes, pseudo);
            }
        }
    }
    st.root = Some(root);
    st.hovered = hovered;
    st.pressed = pressed;
    st.focused = focused;
    let specs = &st.specs;
    let emitted = |rules: Option<&Vec<u32>>| -> Vec<u32> {
        rules.map_or_else(Vec::new, |r| r.iter().filter(|&&ri| specs[ri as usize].emit).map(|ri| ri + 1).collect())
    };
    let mut node_keys: Vec<Ref> = old_nodes.keys().copied().collect();
    if full {
        node_keys.extend(st.nodes.keys().filter(|r| !old_nodes.contains_key(r)));
    }
    let mut n = 0;
    for r in node_keys {
        let (was, now) = (emitted(old_nodes.get(&r)), emitted(st.nodes.get(&r)));
        if was == now {
            continue;
        }
        n += 1;
        ch_inst.raw_set(n, inst_value(lua, r)?)?;
        if now.is_empty() {
            ch_rules.raw_set(n, false)?;
        } else {
            ch_rules.raw_set(n, lua.create_sequence_from(now)?)?;
        }
    }
    let mut host_keys: Vec<Ref> = old_pseudo.keys().copied().collect();
    if full {
        host_keys.extend(st.pseudo.keys().filter(|r| !old_pseudo.contains_key(r)));
    }
    let none: Vec<(Ustr, Vec<u32>)> = Vec::new();
    let mut n = 0;
    for host in host_keys {
        let was = old_pseudo.get(&host).unwrap_or(&none);
        let now = st.pseudo.get(&host).unwrap_or(&none);
        let mut classes: Vec<Ustr> = was.iter().map(|e| e.0).collect();
        classes.extend(now.iter().map(|e| e.0).filter(|c| !was.iter().any(|e| e.0 == *c)));
        for cls in classes {
            let a = was.iter().find(|e| e.0 == cls).map(|e| &e.1);
            let b = now.iter().find(|e| e.0 == cls).map(|e| &e.1);
            if a == b {
                continue;
            }
            n += 1;
            ph_host.raw_set(n, inst_value(lua, host)?)?;
            ph_cls.raw_set(n, cls.as_str())?;
            match b {
                Some(list) => ph_rules.raw_set(n, lua.create_sequence_from(list.iter().map(|ri| ri + 1))?)?,
                None => ph_rules.raw_set(n, false)?,
            }
        }
    }
    Ok((ch_inst, ch_rules, ph_host, ph_cls, ph_rules, st.need_hover))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_compound_child_pseudo_and_state_selectors() {
        let alts = parse_selector("Frame.card#Main > TextLabel:hover, &.active::UIStroke");
        assert_eq!(alts.len(), 2);
        assert_eq!(alts[0].len(), 2);
        assert_eq!(alts[0][0].rel, Rel::Desc);
        assert_eq!(alts[0][0].class, Some(ustr("Frame")));
        assert_eq!(alts[0][0].tags, vec![ustr("card")]);
        assert_eq!(alts[0][0].name, Some(ustr("Main")));
        assert_eq!(alts[0][1].rel, Rel::Child);
        assert_eq!(alts[0][1].class, Some(ustr("TextLabel")));
        assert_eq!(alts[0][1].states, vec![GuiStateMatch::Hover]);
        assert_eq!(alts[1].len(), 2);
        assert_eq!(alts[1][0].rel, Rel::Self_);
        assert_eq!(alts[1][0].tags, vec![ustr("active")]);
        assert_eq!(alts[1][1].rel, Rel::Pseudo);
        assert_eq!(alts[1][1].class, Some(ustr("UIStroke")));
    }
}
