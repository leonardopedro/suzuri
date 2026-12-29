//! L10 Stage A/B/C protocol: the retained-tree UI wire grammar, host policy,
//! structural refusals, and the L9 TLV / Mode A ring transport.
//!
//! The wire grammar mirrors `../australVM/safestos/cranelift/src/ui.rs`, so a
//! module's frames decode the same way on every host tier. The GPUI renderer
//! lives in `markdown_live_preview::l10_host`; the Tier-0 CPU renderer lives in
//! `suzuri_composer::l10_cpu`.

use std::collections::BTreeMap;

/// The `Message` field tag carrying a description.
pub const UI_TAG_DESCRIBE: u16 = 0x7501;
/// The `Message` field tag carrying a patch.
pub const UI_TAG_PATCH: u16 = 0x7502;

/// A style token this host does not resolve.
pub const LFI_UI_TOKEN: &str = "LFI-7140";
/// A patch for a node id this mount did not issue.
pub const LFI_UI_NODE: &str = "LFI-7141";
/// A described element kind outside the closed vocabulary.
pub const LFI_UI_KIND: &str = "LFI-7142";
/// A frame that is not the description or patch this host expects.
pub const LFI_UI_FRAME: &str = "LFI-7143";
/// A tree that exceeds the transport caps.
pub const LFI_MESSAGE: &str = "LFI-7130";

pub const MAX_DEPTH: usize = 32;
pub const MAX_NODES: usize = 4096;

/// A node id issued by the host when it mounts a tree.
pub type NodeId = u32;

/// The owned value grammar over the L9 TLV transport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wire {
    Text(String),
    Int(i64),
    Bytes(Vec<u8>),
    Node(Vec<Wire>),
}

/// One frame: a tag and its wire value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub fields: Vec<(u16, Wire)>,
}

/// The closed element vocabulary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Panel,
    Label,
    Button,
    Math,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Panel, Kind::Label, Kind::Button, Kind::Math];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Panel => "panel",
            Kind::Label => "label",
            Kind::Button => "button",
            Kind::Math => "math",
        }
    }

    pub fn from_name(name: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Element {
    pub kind: Kind,
    pub set: Vec<(String, u32)>,
    pub children: Vec<Element>,
}

impl Element {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            set: Vec::new(),
            children: Vec::new(),
        }
    }

    pub fn set(mut self, token: &str, value: u32) -> Self {
        self.set.push((token.to_string(), value));
        self
    }

    pub fn child(mut self, child: Element) -> Self {
        self.children.push(child);
        self
    }

    pub fn to_wire(&self) -> Wire {
        Wire::Node(vec![
            Wire::Text(self.kind.name().to_string()),
            Wire::Node(
                self.set
                    .iter()
                    .map(|(token, value)| {
                        Wire::Node(vec![Wire::Text(token.clone()), Wire::Int(*value as i64)])
                    })
                    .collect(),
            ),
            Wire::Node(self.children.iter().map(Element::to_wire).collect()),
        ])
    }

    pub fn from_wire(wire: &Wire, depth: usize) -> Result<Element, String> {
        if depth > MAX_DEPTH {
            return Err(format!(
                "{LFI_MESSAGE}: a described tree nests past the cap of {MAX_DEPTH}"
            ));
        }
        let parts = match wire {
            Wire::Node(parts) if parts.len() == 3 => parts,
            _ => {
                return Err(format!(
                    "{LFI_UI_FRAME}: an element is [kind, settings, children], got {wire:?}"
                ));
            }
        };
        let name = match &parts[0] {
            Wire::Text(name) => name,
            other => {
                return Err(format!(
                    "{LFI_UI_FRAME}: an element's kind is text, got {other:?}"
                ));
            }
        };
        let kind = Kind::from_name(name).ok_or_else(|| {
            format!(
                "{LFI_UI_KIND}: a described tree names element kind '{name}', which this host \
                 does not know"
            )
        })?;
        let settings = match &parts[1] {
            Wire::Node(settings) => settings,
            other => {
                return Err(format!(
                    "{LFI_UI_FRAME}: an element's settings are a node, got {other:?}"
                ));
            }
        };
        let mut set = Vec::with_capacity(settings.len());
        for setting in settings {
            let pair = match setting {
                Wire::Node(pair) if pair.len() == 2 => pair,
                other => {
                    return Err(format!(
                        "{LFI_UI_FRAME}: a `set` rule is [token, value], got {other:?}"
                    ));
                }
            };
            let token = match &pair[0] {
                Wire::Text(token) => token.clone(),
                other => {
                    return Err(format!(
                        "{LFI_UI_FRAME}: a `set` token is text, got {other:?}"
                    ));
                }
            };
            let value = u32::try_from(match pair[1] {
                Wire::Int(value) => value,
                ref other => {
                    return Err(format!(
                        "{LFI_UI_FRAME}: a `set` value is an integer, got {other:?}"
                    ));
                }
            })
            .map_err(|_| format!("{LFI_UI_FRAME}: a `set` value outside the u32 range"))?;
            set.push((token, value));
        }
        let children = match &parts[2] {
            Wire::Node(children) => children,
            other => {
                return Err(format!(
                    "{LFI_UI_FRAME}: an element's children are a node, got {other:?}"
                ));
            }
        };
        let mut element = Element {
            kind,
            set,
            children: Vec::with_capacity(children.len()),
        };
        for child in children {
            element.children.push(Element::from_wire(child, depth + 1)?);
        }
        Ok(element)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenRule {
    Host(u32),
    Themed,
}

/// The closed set of style tokens this host resolves.
#[derive(Clone, Debug, Default)]
pub struct Policy {
    tokens: BTreeMap<String, TokenRule>,
}

impl Policy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pinned(mut self, token: &str, value: u32) -> Self {
        self.tokens
            .insert(token.to_string(), TokenRule::Host(value));
        self
    }

    pub fn themed(mut self, token: &str) -> Self {
        self.tokens.insert(token.to_string(), TokenRule::Themed);
        self
    }

    pub fn rule(&self, token: &str) -> Option<TokenRule> {
        self.tokens.get(token).copied()
    }

    pub fn tokens(&self) -> impl Iterator<Item = (&str, TokenRule)> {
        self.tokens
            .iter()
            .map(|(name, rule)| (name.as_str(), *rule))
    }
}

/// The host policy for L10 blocks. Palette and chrome tokens are pinned; only
/// content references and spacing are left to the module.
pub fn host_policy() -> Policy {
    Policy::new()
        .pinned("fg", 0)
        .pinned("bg", 0)
        .pinned("accent", 0)
        .themed("content")
        .themed("gap")
        .themed("padding")
        .themed("size")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mounted {
    pub id: NodeId,
    pub kind: Kind,
    pub style: BTreeMap<String, u32>,
    pub children: Vec<NodeId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    nodes: Vec<Mounted>,
}

impl Mount {
    pub fn from_message(message: &Message, policy: &Policy) -> Result<Mount, String> {
        let wire = one_field(message, UI_TAG_DESCRIBE)?;
        let tree = Element::from_wire(wire, 1)?;
        mount(&tree, policy)
    }

    pub fn apply_message(&self, policy: &Policy, message: &Message) -> Result<Mounted, String> {
        let wire = one_field(message, UI_TAG_PATCH)?;
        let patch = Patch::from_wire(wire)?;
        self.apply(policy, &patch)
    }

    /// Applies a patch and keeps it, so the next render reads the new style.
    pub fn apply_message_in_place(
        &mut self,
        policy: &Policy,
        message: &Message,
    ) -> Result<Mounted, String> {
        let wire = one_field(message, UI_TAG_PATCH)?;
        let patch = Patch::from_wire(wire)?;
        self.apply_in_place(policy, &patch)
    }

    pub fn nodes(&self) -> &[Mounted] {
        &self.nodes
    }

    pub fn get(&self, id: NodeId) -> Option<&Mounted> {
        self.nodes.iter().find(|node| node.id == id)
    }

    pub fn root(&self) -> Option<&Mounted> {
        self.nodes.first()
    }

    pub fn apply(&self, policy: &Policy, patch: &Patch) -> Result<Mounted, String> {
        let mut node = self.get(patch.id).cloned().ok_or_else(|| {
            format!(
                "{LFI_UI_NODE}: patch names node {} but this mount issued {} node(s)",
                patch.id,
                self.nodes.len()
            )
        })?;
        apply_patch_to_node(&mut node, policy, patch)?;
        Ok(node)
    }

    pub fn apply_in_place(
        &mut self,
        policy: &Policy,
        patch: &Patch,
    ) -> Result<Mounted, String> {
        let count = self.nodes.len();
        let node = self
            .nodes
            .iter_mut()
            .find(|node| node.id == patch.id)
            .ok_or_else(|| {
                format!(
                    "{LFI_UI_NODE}: patch names node {} but this mount issued {count} node(s)",
                    patch.id
                )
            })?;
        apply_patch_to_node(node, policy, patch)?;
        Ok(node.clone())
    }
}

fn apply_patch_to_node(
    node: &mut Mounted,
    policy: &Policy,
    patch: &Patch,
) -> Result<(), String> {
    for (token, value) in &patch.set {
        match policy.rule(token) {
            None => {
                return Err(format!(
                    "{LFI_UI_TOKEN}: patch names style token '{token}', which this host \
                     does not resolve"
                ));
            }
            Some(TokenRule::Host(_)) => {}
            Some(TokenRule::Themed) => {
                node.style.insert(token.clone(), *value);
            }
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Patch {
    pub id: NodeId,
    pub set: Vec<(String, u32)>,
}

impl Patch {
    pub fn to_wire(&self) -> Wire {
        Wire::Node(vec![
            Wire::Int(self.id as i64),
            Wire::Node(
                self.set
                    .iter()
                    .map(|(token, value)| {
                        Wire::Node(vec![Wire::Text(token.clone()), Wire::Int(*value as i64)])
                    })
                    .collect(),
            ),
        ])
    }

    pub fn from_wire(wire: &Wire) -> Result<Patch, String> {
        let parts = match wire {
            Wire::Node(parts) if parts.len() == 2 => parts,
            _ => {
                return Err(format!(
                    "{LFI_UI_FRAME}: a patch is [node_id, settings], got {wire:?}"
                ));
            }
        };
        let id = u32::try_from(match parts[0] {
            Wire::Int(id) => id,
            ref other => {
                return Err(format!(
                    "{LFI_UI_FRAME}: a patch's node id is an integer, got {other:?}"
                ));
            }
        })
        .map_err(|_| format!("{LFI_UI_FRAME}: a patch node id outside the u32 range"))?;
        let settings = match &parts[1] {
            Wire::Node(settings) => settings,
            other => {
                return Err(format!(
                    "{LFI_UI_FRAME}: a patch's settings are a node, got {other:?}"
                ));
            }
        };
        let mut set = Vec::with_capacity(settings.len());
        for setting in settings {
            let pair = match setting {
                Wire::Node(pair) if pair.len() == 2 => pair,
                other => {
                    return Err(format!(
                        "{LFI_UI_FRAME}: a `set` rule is [token, value], got {other:?}"
                    ));
                }
            };
            let token = match &pair[0] {
                Wire::Text(token) => token.clone(),
                other => {
                    return Err(format!(
                        "{LFI_UI_FRAME}: a `set` token is text, got {other:?}"
                    ));
                }
            };
            let value = u32::try_from(match pair[1] {
                Wire::Int(value) => value,
                ref other => {
                    return Err(format!(
                        "{LFI_UI_FRAME}: a `set` value is an integer, got {other:?}"
                    ));
                }
            })
            .map_err(|_| format!("{LFI_UI_FRAME}: a `set` value outside the u32 range"))?;
            set.push((token, value));
        }
        Ok(Patch { id, set })
    }
}

pub fn describe_message(element: &Element) -> Message {
    Message {
        fields: vec![(UI_TAG_DESCRIBE, element.to_wire())],
    }
}

pub fn patch_message(patch: &Patch) -> Message {
    Message {
        fields: vec![(UI_TAG_PATCH, patch.to_wire())],
    }
}

fn one_field(message: &Message, expected: u16) -> Result<&Wire, String> {
    match message.fields.as_slice() {
        [(tag, wire)] if *tag == expected => Ok(wire),
        [(tag, _)] => Err(format!(
            "{LFI_UI_FRAME}: expected frame tag {expected:#06x}, got {tag:#06x}"
        )),
        fields => Err(format!(
            "{LFI_UI_FRAME}: expected one field per frame, got {} field(s)",
            fields.len()
        )),
    }
}

pub fn mount(tree: &Element, policy: &Policy) -> Result<Mount, String> {
    let mut nodes = Vec::new();
    walk(tree, policy, &BTreeMap::new(), 1, &mut nodes)?;
    Ok(Mount { nodes })
}

fn walk(
    element: &Element,
    policy: &Policy,
    inherited: &BTreeMap<String, u32>,
    depth: usize,
    out: &mut Vec<Mounted>,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!(
            "{LFI_MESSAGE}: a described tree nests {depth} deep, past the cap of {MAX_DEPTH}"
        ));
    }
    if out.len() >= MAX_NODES {
        return Err(format!(
            "{LFI_MESSAGE}: a described tree holds more than {MAX_NODES} node(s)"
        ));
    }

    let mut style = inherited.clone();
    for (token, value) in &element.set {
        match policy.rule(token) {
            None => {
                return Err(format!(
                    "{LFI_UI_TOKEN}: a {} names style token '{token}', which this host does \
                     not resolve",
                    element.kind.name()
                ));
            }
            Some(TokenRule::Themed) => {
                style.insert(token.clone(), *value);
            }
            Some(TokenRule::Host(_)) => {}
        }
    }
    for (token, rule) in policy.tokens() {
        if let TokenRule::Host(value) = rule {
            style.insert(token.to_string(), value);
        }
    }

    let id = out.len() as NodeId;
    out.push(Mounted {
        id,
        kind: element.kind,
        style: style.clone(),
        children: Vec::new(),
    });
    for child in &element.children {
        let before = out.len();
        walk(child, policy, &style, depth + 1, out)?;
        if let Some(node) = out.get_mut(id as usize) {
            node.children.push(before as NodeId);
        }
    }
    Ok(())
}

/// Parsed info string of an `l10` fenced block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct L10Spec {
    pub module: String,
    pub rolled_up: bool,
}

/// Split fence options on unquoted whitespace, keeping quoted values whole.
pub(crate) fn option_pairs(rest: &str) -> Option<Vec<(&str, &str)>> {
    let mut options = Vec::new();
    let bytes = rest.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let key_start = index;
        while index < bytes.len() && bytes[index] != b'=' && !bytes[index].is_ascii_whitespace()
        {
            index += 1;
        }
        if index >= bytes.len() || bytes[index] != b'=' {
            return None;
        }
        let key = &rest[key_start..index];
        index += 1;
        let value_start = index;
        if index < bytes.len() && bytes[index] == b'"' {
            index += 1;
            let inner_start = index;
            while index < bytes.len() && bytes[index] != b'"' {
                index += 1;
            }
            if index >= bytes.len() {
                return None;
            }
            let value = &rest[inner_start..index];
            index += 1;
            if index < bytes.len() && !bytes[index].is_ascii_whitespace() {
                return None;
            }
            options.push((key, value));
        } else {
            while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            options.push((key, &rest[value_start..index]));
        }
    }
    Some(options)
}

/// Read a fenced block's info string as an `l10` mount declaration. Returns
/// `None` for another fence kind, an unknown option, or a malformed value.
pub fn parse_l10_info(info: &str) -> Option<L10Spec> {
    let mut rest = info.trim_start();
    let name_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    if &rest[..name_end] != "l10" {
        return None;
    }
    rest = &rest[name_end..];
    let mut module = String::new();
    let mut rolled_up = false;
    for (key, value) in option_pairs(rest)? {
        match key {
            "module" => module = value.to_string(),
            "rolled_up" => {
                rolled_up = match value {
                    "true" | "1" => true,
                    "false" | "0" => false,
                    _ => return None,
                };
            }
            _ => return None,
        }
    }
    Some(L10Spec { module, rolled_up })
}

/// Rewrite an `l10` info string with the requested `rolled_up` value,
/// keeping the module name. Returns `None` when the info string is not a
/// valid `l10` declaration.
pub fn with_l10_rolled_up(info: &str, rolled_up: bool) -> Option<String> {
    let spec = parse_l10_info(info)?;
    let mut out = String::from("l10");
    if !spec.module.is_empty() {
        out.push_str(" module=\"");
        out.push_str(&spec.module);
        out.push('"');
    }
    out.push_str(if rolled_up {
        " rolled_up=true"
    } else {
        " rolled_up=false"
    });
    Some(out)
}

/// Read the host-owned content table from an `l10` fence body.
pub fn parse_l10_content(text: &str) -> L10Content {
    let mut content = L10Content::default();
    for line in text.lines() {
        let line = line.trim();
        let (kind, rest) = match line.split_once(' ') {
            Some((kind, rest)) => (kind, rest),
            None => continue,
        };
        let Some((id, value)) = rest.split_once('=') else {
            continue;
        };
        let Ok(id) = id.trim().parse::<u32>() else {
            continue;
        };
        let value = value.trim().to_string();
        match kind {
            "label" => {
                content.labels.insert(id, value);
            }
            "math" => {
                content.math.insert(id, value);
            }
            _ => {}
        }
    }
    content
}

/// Host-side strings a module's `content` token selects. The table is host
/// owned; a module can name an entry but cannot inject chrome or styling.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct L10Content {
    pub labels: BTreeMap<u32, String>,
    pub math: BTreeMap<u32, String>,
}

impl L10Content {
    pub fn label(&self, id: u32) -> &str {
        self.labels.get(&id).map(String::as_str).unwrap_or("")
    }

    pub fn math(&self, id: u32) -> &str {
        self.math.get(&id).map(String::as_str).unwrap_or("")
    }
}

// ---------------------------------------------------------------------------
// L9 TLV transport and the Mode A ring page
// ---------------------------------------------------------------------------
//
// This mirrors `../australVM/safestos/cranelift/src/ipc.rs` so the host decodes
// the ring page a `cps_worker` module left in its arena memfd byte for byte.
// Every index and declared length is checked before use; a frame the transport
// refuses is rejected here, before the UI grammar looks at it.

/// A ring index outside the slots the host installed.
pub const LFI_RING_INDEX: &str = "LFI-7101";
/// A slot whose declared length exceeds the slot.
pub const LFI_RING_SLOT_LENGTH: &str = "LFI-7103";
/// A control page that is not the ring layout the host installed.
pub const LFI_RING_CONTROL: &str = "LFI-7105";
/// A ring page from another run generation.
pub const LFI_RING_GENERATION: &str = "LFI-7106";
/// A ring with no free slot.
pub const LFI_RING_FULL: &str = "LFI-7111";

/// The largest message the transport frames, control bytes included.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
/// The largest number of fields a message may carry.
pub const MAX_FIELDS: usize = 64;

const WIRE_MAGIC: [u8; 4] = *b"LFIM";
const WIRE_VERSION: u8 = 1;
const KIND_INT: u8 = 1;
const KIND_BYTES: u8 = 2;
const KIND_TEXT: u8 = 3;
const KIND_NODE: u8 = 4;

/// The ring's control page size.
pub const RING_CONTROL_BYTES: usize = 4096;
const RING_MAGIC: [u8; 4] = *b"LFIR";
const RING_VERSION: u8 = 1;
const RING_SLOT_HEADER_BYTES: usize = 4;
const RING_HEAD: usize = 8;
const RING_TAIL: usize = 16;
const RING_SLOTS_OFFSET: usize = 24;
const RING_SLOT_BYTES_OFFSET: usize = 32;
const RING_GENERATION_OFFSET: usize = 40;

impl Message {
    /// Frame the message as the L9 TLV payload.
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        if self.fields.len() > MAX_FIELDS {
            return Err(format!(
                "{LFI_MESSAGE}: {}-field message exceeds the cap of {MAX_FIELDS}",
                self.fields.len()
            ));
        }
        let mut out = Vec::new();
        out.extend_from_slice(&WIRE_MAGIC);
        out.push(WIRE_VERSION);
        out.extend_from_slice(&(self.fields.len() as u16).to_le_bytes());
        let mut nodes = 0usize;
        for (tag, wire) in &self.fields {
            out.extend_from_slice(&tag.to_le_bytes());
            encode_wire(wire, 0, &mut nodes, &mut out)?;
        }
        if out.len() > MAX_MESSAGE_BYTES {
            return Err(format!(
                "{LFI_MESSAGE}: {}-byte message exceeds the cap of {MAX_MESSAGE_BYTES}",
                out.len()
            ));
        }
        Ok(out)
    }

    /// Parse a framed message, checking every declared length before reading it.
    pub fn decode(bytes: &[u8]) -> Result<Message, String> {
        let mut reader = Reader { bytes, pos: 0 };
        if reader.take(4)? != WIRE_MAGIC {
            return Err(format!("{LFI_MESSAGE}: not an L9 message"));
        }
        let version = reader.take(1)?[0];
        if version != WIRE_VERSION {
            return Err(format!(
                "{LFI_MESSAGE}: wire version {version} is not {WIRE_VERSION}"
            ));
        }
        let count = u16::from_le_bytes(read_pair(reader.take(2)?)?) as usize;
        if count > MAX_FIELDS {
            return Err(format!(
                "{LFI_MESSAGE}: {count}-field message exceeds the cap of {MAX_FIELDS}"
            ));
        }
        let mut nodes = 0usize;
        let mut fields = Vec::with_capacity(count);
        for _ in 0..count {
            let tag = u16::from_le_bytes(read_pair(reader.take(2)?)?);
            fields.push((tag, decode_wire(&mut reader, 0, &mut nodes)?));
        }
        if reader.pos != bytes.len() {
            return Err(format!(
                "{LFI_MESSAGE}: {} trailing byte(s) after the last field",
                bytes.len() - reader.pos
            ));
        }
        Ok(Message { fields })
    }
}

fn read_pair(bytes: &[u8]) -> Result<[u8; 2], String> {
    let pair: [u8; 2] = bytes
        .try_into()
        .map_err(|_| format!("{LFI_MESSAGE}: expected 2 bytes"))?;
    Ok(pair)
}

fn read_quad(bytes: &[u8]) -> Result<[u8; 4], String> {
    let quad: [u8; 4] = bytes
        .try_into()
        .map_err(|_| format!("{LFI_MESSAGE}: expected 4 bytes"))?;
    Ok(quad)
}

fn read_long(bytes: &[u8]) -> Result<[u8; 8], String> {
    let long: [u8; 8] = bytes
        .try_into()
        .map_err(|_| format!("{LFI_MESSAGE}: expected 8 bytes"))?;
    Ok(long)
}

fn encode_wire(
    wire: &Wire,
    depth: usize,
    nodes: &mut usize,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!(
            "{LFI_MESSAGE}: message tree depth {depth} exceeds the cap of {MAX_DEPTH}"
        ));
    }
    match wire {
        Wire::Int(value) => {
            out.push(KIND_INT);
            out.extend_from_slice(&8u32.to_le_bytes());
            out.extend_from_slice(&value.to_le_bytes());
        }
        Wire::Bytes(bytes) => {
            let len = u32::try_from(bytes.len())
                .map_err(|_| format!("{LFI_MESSAGE}: field is longer than u32"))?;
            out.push(KIND_BYTES);
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(bytes);
        }
        Wire::Text(text) => {
            let len = u32::try_from(text.len())
                .map_err(|_| format!("{LFI_MESSAGE}: field is longer than u32"))?;
            out.push(KIND_TEXT);
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        Wire::Node(children) => {
            *nodes += 1;
            if *nodes > MAX_NODES {
                return Err(format!(
                    "{LFI_MESSAGE}: message holds more than {MAX_NODES} tree nodes"
                ));
            }
            let count = u32::try_from(children.len())
                .map_err(|_| format!("{LFI_MESSAGE}: node holds more than u32 children"))?;
            let mut body = Vec::new();
            body.extend_from_slice(&count.to_le_bytes());
            for child in children {
                encode_wire(child, depth + 1, nodes, &mut body)?;
            }
            let len = u32::try_from(body.len())
                .map_err(|_| format!("{LFI_MESSAGE}: node is longer than u32"))?;
            out.push(KIND_NODE);
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&body);
        }
    }
    Ok(())
}

fn decode_wire(reader: &mut Reader<'_>, depth: usize, nodes: &mut usize) -> Result<Wire, String> {
    if depth > MAX_DEPTH {
        return Err(format!(
            "{LFI_MESSAGE}: message tree depth {depth} exceeds the cap of {MAX_DEPTH}"
        ));
    }
    let kind = reader.take(1)?[0];
    let declared = u32::from_le_bytes(read_quad(reader.take(4)?)?) as usize;
    let body = reader.take(declared)?;
    match kind {
        KIND_INT => {
            if body.len() != 8 {
                return Err(format!(
                    "{LFI_MESSAGE}: integer field declares {} byte(s), not 8",
                    body.len()
                ));
            }
            Ok(Wire::Int(i64::from_le_bytes(read_long(body)?)))
        }
        KIND_BYTES => Ok(Wire::Bytes(body.to_vec())),
        KIND_TEXT => String::from_utf8(body.to_vec())
            .map(Wire::Text)
            .map_err(|_| format!("{LFI_MESSAGE}: text field is not UTF-8")),
        KIND_NODE => {
            *nodes += 1;
            if *nodes > MAX_NODES {
                return Err(format!(
                    "{LFI_MESSAGE}: message holds more than {MAX_NODES} tree nodes"
                ));
            }
            let mut inner = Reader { bytes: body, pos: 0 };
            let count = u32::from_le_bytes(read_quad(inner.take(4)?)?) as usize;
            let mut children = Vec::with_capacity(count.min(MAX_NODES));
            for _ in 0..count {
                children.push(decode_wire(&mut inner, depth + 1, nodes)?);
            }
            if inner.pos != body.len() {
                return Err(format!(
                    "{LFI_MESSAGE}: {} trailing byte(s) after the last child",
                    body.len() - inner.pos
                ));
            }
            Ok(Wire::Node(children))
        }
        other => Err(format!("{LFI_MESSAGE}: unknown field kind {other}")),
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        let remaining = self.bytes.len().saturating_sub(self.pos);
        if len > remaining {
            return Err(format!(
                "{LFI_MESSAGE}: field declares {len} byte(s) but {remaining} remain"
            ));
        }
        let start = self.pos;
        self.pos += len;
        Ok(&self.bytes[start..start + len])
    }
}

/// The ring shape the host installed in the module's arena page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingLayout {
    pub slots: u32,
    pub slot_bytes: u32,
}

impl RingLayout {
    pub fn new(slots: u32, slot_bytes: u32) -> Self {
        Self { slots, slot_bytes }
    }

    pub fn span(&self) -> usize {
        RING_CONTROL_BYTES + self.slots as usize * self.slot_bytes as usize
    }

    fn validate(&self) -> Result<(), String> {
        if self.slots == 0 {
            return Err(format!("{LFI_RING_CONTROL}: a ring needs at least one slot"));
        }
        if self.slot_bytes <= RING_SLOT_HEADER_BYTES as u32 {
            return Err(format!(
                "{LFI_RING_CONTROL}: a {}-byte slot cannot hold its own length",
                self.slot_bytes
            ));
        }
        if self.slot_bytes as usize > MAX_MESSAGE_BYTES {
            return Err(format!(
                "{LFI_RING_CONTROL}: a {}-byte slot exceeds the message cap of {MAX_MESSAGE_BYTES}",
                self.slot_bytes
            ));
        }
        Ok(())
    }
}

fn control_u64(arena: &[u8], at: usize) -> Option<u64> {
    arena
        .get(at..at + 8)
        .map(|bytes| u64::from_le_bytes(bytes.try_into().unwrap_or([0; 8])))
}

fn set_control_u64(arena: &mut [u8], at: usize, value: u64) {
    if let Some(slot) = arena.get_mut(at..at + 8) {
        slot.copy_from_slice(&value.to_le_bytes());
    }
}

/// Install a ring in the first `layout.span()` bytes of the arena page.
///
/// The host owns the page and stamps its run `generation`; `ring_pop` refuses a
/// page whose counter is not the one the host expects, so a slot left over from
/// an earlier run is never read as a frame of this run.
pub fn ring_init(arena: &mut [u8], layout: RingLayout, generation: u64) -> Result<(), String> {
    layout.validate()?;
    let span = layout.span();
    if arena.len() < span {
        return Err(format!(
            "{LFI_RING_CONTROL}: a {}x{} ring needs {span} byte(s), the region has {}",
            layout.slots,
            layout.slot_bytes,
            arena.len()
        ));
    }
    arena[..span].fill(0);
    arena[..4].copy_from_slice(&RING_MAGIC);
    arena[4] = RING_VERSION;
    set_control_u64(arena, RING_SLOTS_OFFSET, layout.slots as u64);
    set_control_u64(arena, RING_SLOT_BYTES_OFFSET, layout.slot_bytes as u64);
    set_control_u64(arena, RING_GENERATION_OFFSET, generation);
    Ok(())
}

/// Re-check the control page against the layout the host installed.
fn ring_control(arena: &[u8], layout: RingLayout) -> Result<(u64, u64), String> {
    layout.validate()?;
    let span = layout.span();
    if arena.len() < span {
        return Err(format!(
            "{LFI_RING_CONTROL}: the ring region is {} byte(s), the layout needs {span}",
            arena.len()
        ));
    }
    if arena.get(..4) != Some(&RING_MAGIC) || arena.get(4) != Some(&RING_VERSION) {
        return Err(format!("{LFI_RING_CONTROL}: the control page is not an L9 ring"));
    }
    let slots = control_u64(arena, RING_SLOTS_OFFSET).unwrap_or(0);
    let slot_bytes = control_u64(arena, RING_SLOT_BYTES_OFFSET).unwrap_or(0);
    if slots != layout.slots as u64 || slot_bytes != layout.slot_bytes as u64 {
        return Err(format!(
            "{LFI_RING_CONTROL}: the control page says {slots}x{slot_bytes}, the host installed {}x{}",
            layout.slots, layout.slot_bytes
        ));
    }
    Ok((
        control_u64(arena, RING_HEAD).unwrap_or(0),
        control_u64(arena, RING_TAIL).unwrap_or(0),
    ))
}

fn slot_offset(layout: RingLayout, index: u64) -> Result<usize, String> {
    if index >= layout.slots as u64 {
        return Err(format!(
            "{LFI_RING_INDEX}: ring index {index} is outside the {} slot(s) the host installed",
            layout.slots
        ));
    }
    let offset = RING_CONTROL_BYTES + index as usize * layout.slot_bytes as usize;
    offset
        .checked_add(layout.slot_bytes as usize)
        .filter(|end| *end <= layout.span())
        .map(|_| offset)
        .ok_or_else(|| {
            format!(
                "{LFI_RING_INDEX}: ring slot {index} is outside the ring span of {}",
                layout.span()
            )
        })
}

/// Append one framed message to the ring. Returns the slot index used.
pub fn ring_push(
    arena: &mut [u8],
    layout: RingLayout,
    message: &Message,
) -> Result<u64, String> {
    let (head, tail) = ring_control(arena, layout)?;
    if tail > head {
        return Err(format!(
            "{LFI_RING_INDEX}: ring tail {tail} is past its head {head}"
        ));
    }
    if head - tail >= layout.slots as u64 {
        return Err(format!(
            "{LFI_RING_FULL}: the ring's {} slot(s) are all full",
            layout.slots
        ));
    }
    let payload = message.encode()?;
    let room = layout.slot_bytes as usize - RING_SLOT_HEADER_BYTES;
    if payload.len() > room {
        return Err(format!(
            "{LFI_RING_SLOT_LENGTH}: a {}-byte message does not fit a {room}-byte slot",
            payload.len()
        ));
    }
    let index = head % layout.slots as u64;
    let offset = slot_offset(layout, index)?;
    let end = offset + layout.slot_bytes as usize;
    let region_bytes = arena.len();
    let slot = arena.get_mut(offset..end).ok_or_else(|| {
        format!(
            "{LFI_RING_INDEX}: slot {index} is outside the ring region of {region_bytes} byte(s)"
        )
    })?;
    slot[..RING_SLOT_HEADER_BYTES].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    slot[RING_SLOT_HEADER_BYTES..RING_SLOT_HEADER_BYTES + payload.len()].copy_from_slice(&payload);
    set_control_u64(arena, RING_HEAD, head + 1);
    Ok(index)
}

/// Pop the oldest message from the ring, checking every index before use.
pub fn ring_pop(
    arena: &mut [u8],
    layout: RingLayout,
    generation: u64,
) -> Result<Option<Message>, String> {
    let (head, tail) = ring_control(arena, layout)?;
    let installed = control_u64(arena, RING_GENERATION_OFFSET).unwrap_or(0);
    if installed != generation {
        return Err(format!(
            "{LFI_RING_GENERATION}: the ring belongs to run {installed}, this run is {generation}"
        ));
    }
    if tail > head {
        return Err(format!(
            "{LFI_RING_INDEX}: ring tail {tail} is past its head {head}"
        ));
    }
    if tail >= layout.slots as u64 {
        return Err(format!(
            "{LFI_RING_INDEX}: ring tail {tail} is outside the {} slot(s) the host installed",
            layout.slots
        ));
    }
    if head == tail {
        return Ok(None);
    }
    let offset = slot_offset(layout, tail)?;
    let end = offset + layout.slot_bytes as usize;
    let slot = arena.get(offset..end).ok_or_else(|| {
        format!(
            "{LFI_RING_INDEX}: slot {tail} is outside the ring region of {} byte(s)",
            arena.len()
        )
    })?;
    let declared = u32::from_le_bytes(read_quad(&slot[..RING_SLOT_HEADER_BYTES])?) as usize;
    let room = layout.slot_bytes as usize - RING_SLOT_HEADER_BYTES;
    if declared > room {
        return Err(format!(
            "{LFI_RING_SLOT_LENGTH}: slot {tail} declares {declared} byte(s), the slot holds {room}"
        ));
    }
    let message = Message::decode(&slot[RING_SLOT_HEADER_BYTES..RING_SLOT_HEADER_BYTES + declared])?;
    set_control_u64(arena, RING_TAIL, tail + 1);
    Ok(Some(message))
}

/// One frame a host drain applied, in the order it was applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Applied {
    Describe(Mount),
    Patch(Mounted),
}

/// The host's L10 session over one module run: a mounted tree and the ring it
/// drains. A description replaces the tree; a patch must name a node id the
/// current tree issued, so a patch before any description is a refusal.
pub struct L10Stream {
    pub layout: RingLayout,
    pub generation: u64,
    pub mount: Option<Mount>,
}

impl L10Stream {
    pub fn new(layout: RingLayout, generation: u64) -> Self {
        Self {
            layout,
            generation,
            mount: None,
        }
    }

    /// A stream fed decoded frames directly, with no ring page behind it.
    pub fn detached() -> Self {
        Self::new(RingLayout::new(1, MAX_MESSAGE_BYTES as u32), 0)
    }

    /// Pop and apply every frame the module left in its ring page.
    pub fn drain_ring(
        &mut self,
        arena: &mut [u8],
        policy: &Policy,
    ) -> Result<Vec<Applied>, String> {
        let mut applied = Vec::new();
        while let Some(message) = ring_pop(arena, self.layout, self.generation)? {
            applied.push(self.accept(&message, policy)?);
        }
        Ok(applied)
    }

    /// Parse one framed TLV payload and apply it.
    pub fn accept_bytes(&mut self, bytes: &[u8], policy: &Policy) -> Result<Applied, String> {
        let message = Message::decode(bytes)?;
        self.accept(&message, policy)
    }

    /// Apply one frame to the current mount.
    pub fn accept(&mut self, message: &Message, policy: &Policy) -> Result<Applied, String> {
        let tag = match message.fields.as_slice() {
            [(tag, _)] => *tag,
            fields => {
                return Err(format!(
                    "{LFI_UI_FRAME}: expected one field per frame, got {} field(s)",
                    fields.len()
                ))
            }
        };
        match tag {
            UI_TAG_DESCRIBE => {
                let mounted = Mount::from_message(message, policy)?;
                self.mount = Some(mounted.clone());
                Ok(Applied::Describe(mounted))
            }
            UI_TAG_PATCH => {
                let current = self.mount.as_mut().ok_or_else(|| {
                    format!(
                        "{LFI_UI_FRAME}: a patch arrived before any description was mounted"
                    )
                })?;
                let updated = current.apply_message_in_place(policy, message)?;
                Ok(Applied::Patch(updated))
            }
            other => Err(format!(
                "{LFI_UI_FRAME}: a UI frame tag of {other:#06x} is neither a description nor a patch"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn describe(element: Element) -> Message {
        describe_message(&element)
    }

    #[test]
    fn valid_wire_frames_mount_all_four_kinds() {
        let tree = Element::new(Kind::Panel)
            .set("gap", 8)
            .set("fg", 999)
            .child(Element::new(Kind::Label).set("content", 1))
            .child(Element::new(Kind::Button).set("content", 2))
            .child(Element::new(Kind::Math).set("content", 3));
        let policy = host_policy();
        let mount = Mount::from_message(&describe(tree), &policy).expect("a valid description");
        let kinds: Vec<Kind> = mount.nodes().iter().map(|node| node.kind).collect();
        assert_eq!(
            kinds,
            vec![Kind::Panel, Kind::Label, Kind::Button, Kind::Math]
        );
        // The host pins `fg` last, so the module's 999 is shadowed.
        assert_eq!(mount.nodes()[0].style.get("fg"), Some(&0));
        assert_eq!(mount.nodes()[0].style.get("gap"), Some(&8));
        // Children are linked in mount order.
        assert_eq!(mount.nodes()[0].children, vec![1, 2, 3]);
    }

    #[test]
    fn patches_only_change_themed_tokens_and_unknown_nodes_fail_closed() {
        let tree = Element::new(Kind::Panel).child(Element::new(Kind::Label).set("content", 1));
        let policy = host_policy();
        let mount = Mount::from_message(&describe(tree), &policy).unwrap();

        let patch = Patch {
            id: 1,
            set: vec![
                ("content".to_string(), 7),
                ("fg".to_string(), 42),
            ],
        };
        let updated = mount
            .apply_message(&policy, &patch_message(&patch))
            .expect("a themed patch");
        assert_eq!(
            updated.style.get("content"),
            Some(&7),
            "a themed token takes the module's value"
        );
        assert_eq!(
            updated.style.get("fg"),
            Some(&0),
            "a pinned token keeps the host's value"
        );

        let bad_node = Patch {
            id: 99,
            set: vec![("content".to_string(), 1)],
        };
        let error = mount
            .apply_message(&policy, &patch_message(&bad_node))
            .expect_err("a patch may not name a node the mount did not issue");
        assert!(error.starts_with(LFI_UI_NODE), "{error}");

        let bad_token = Patch {
            id: 1,
            set: vec![("font_face".to_string(), 1)],
        };
        let error = mount
            .apply_message(&policy, &patch_message(&bad_token))
            .expect_err("an unknown token is refused, never defaulted");
        assert!(error.starts_with(LFI_UI_TOKEN), "{error}");
    }

    #[test]
    fn bad_kinds_frames_and_tokens_fail_with_structural_codes() {
        let policy = host_policy();

        let unknown_kind = Element {
            kind: Kind::Label,
            set: Vec::new(),
            children: Vec::new(),
        };
        let mut wire = unknown_kind.to_wire();
        if let Wire::Node(parts) = &mut wire {
            parts[0] = Wire::Text("webview".to_string());
        }
        let message = Message {
            fields: vec![(UI_TAG_DESCRIBE, wire)],
        };
        let error = Mount::from_message(&message, &policy).expect_err("a closed vocabulary");
        assert!(error.starts_with(LFI_UI_KIND), "{error}");

        let unknown_token = Element::new(Kind::Label).set("font_face", 1);
        let error = Mount::from_message(&describe(unknown_token), &policy)
            .expect_err("an unknown token");
        assert!(error.starts_with(LFI_UI_TOKEN), "{error}");

        let wrong_tag = Message {
            fields: vec![(0x9999, Element::new(Kind::Panel).to_wire())],
        };
        let error = Mount::from_message(&wrong_tag, &policy).expect_err("a wrong frame tag");
        assert!(error.starts_with(LFI_UI_FRAME), "{error}");

        let malformed = Message {
            fields: vec![(UI_TAG_DESCRIBE, Wire::Text("not a tree".to_string()))],
        };
        let error = Mount::from_message(&malformed, &policy).expect_err("a malformed frame");
        assert!(error.starts_with(LFI_UI_FRAME), "{error}");
    }

    #[test]
    fn trees_past_the_depth_cap_are_refused() {
        let mut tree = Element::new(Kind::Label);
        for _ in 0..MAX_DEPTH {
            tree = Element::new(Kind::Panel).child(tree);
        }
        let error = Mount::from_message(&describe(tree), &host_policy())
            .expect_err("a tree deeper than the cap");
        assert!(error.starts_with(LFI_MESSAGE), "{error}");
    }

    #[test]
    fn host_content_table_resolves_label_and_math_sources() {
        let mut content = L10Content::default();
        content.labels.insert(1, "Status".to_string());
        content.math.insert(3, "\\frac{a}{b}".to_string());
        assert_eq!(content.label(1), "Status");
        assert_eq!(content.math(3), "\\frac{a}{b}");
        assert_eq!(content.label(99), "");
        assert_eq!(content.math(99), "");
    }

    #[test]
    fn tlv_frames_round_trip_the_l9_layout() {
        let tree = Element::new(Kind::Panel).child(Element::new(Kind::Label).set("content", 1));
        let message = describe(tree);
        let bytes = message.encode().expect("a framed description");
        // Header: magic, version, field count, then the little-endian frame tag.
        assert_eq!(&bytes[..4], b"LFIM");
        assert_eq!(bytes[4], 1);
        assert_eq!(&bytes[5..7], &1u16.to_le_bytes());
        assert_eq!(&bytes[7..9], &UI_TAG_DESCRIBE.to_le_bytes());
        let decoded = Message::decode(&bytes).expect("a decodable frame");
        assert_eq!(decoded, message);

        let mixed = Message {
            fields: vec![
                (UI_TAG_PATCH, Wire::Bytes(vec![1, 2, 3])),
                (0x7000, Wire::Int(-4)),
                (0x7001, Wire::Text("ok".to_string())),
            ],
        };
        let encoded = mixed.encode().expect("a mixed message");
        assert_eq!(Message::decode(&encoded).expect("decodable"), mixed);

        let truncated = Message::decode(&bytes[..bytes.len() - 1]);
        assert!(truncated.unwrap_err().starts_with(LFI_MESSAGE));
        let mut bad_version = bytes;
        bad_version[4] = 9;
        assert!(Message::decode(&bad_version)
            .unwrap_err()
            .starts_with(LFI_MESSAGE));
    }

    #[test]
    fn ring_frames_drain_into_a_mount_and_patch() {
        let layout = RingLayout::new(4, 4096);
        let mut arena = vec![0u8; layout.span()];
        ring_init(&mut arena, layout, 7).expect("a ring page");
        let tree = Element::new(Kind::Panel)
            .set("gap", 8)
            .child(Element::new(Kind::Label).set("content", 1));
        ring_push(&mut arena, layout, &describe(tree.clone())).expect("a queued description");
        let patch = Patch {
            id: 1,
            set: vec![("content".to_string(), 5)],
        };
        ring_push(&mut arena, layout, &patch_message(&patch)).expect("a queued patch");

        let policy = host_policy();
        let mut stream = L10Stream::new(layout, 7);
        let applied = stream.drain_ring(&mut arena, &policy).expect("a drain");
        assert_eq!(applied.len(), 2);
        assert!(matches!(&applied[0], Applied::Describe(mount) if mount.nodes().len() == 2));
        assert!(matches!(&applied[1], Applied::Patch(node) if node.id == 1 && node.style.get("content") == Some(&5)));
        assert_eq!(
            stream
                .mount
                .as_ref()
                .and_then(|mount| mount.get(1))
                .and_then(|node| node.style.get("content")),
            Some(&5)
        );
        assert!(stream
            .drain_ring(&mut arena, &policy)
            .expect("an empty drain")
            .is_empty());

        // The same frame bytes are accepted without a ring.
        let mut direct = L10Stream::new(layout, 7);
        let bytes = describe_message(&tree).encode().expect("framed");
        let applied = direct.accept_bytes(&bytes, &policy).expect("a direct frame");
        assert!(matches!(applied, Applied::Describe(_)));
    }

    #[test]
    fn ring_refuses_a_foreign_generation_and_tampered_bounds() {
        let layout = RingLayout::new(2, 512);
        let mut arena = vec![0u8; layout.span()];
        ring_init(&mut arena, layout, 3).expect("a ring page");
        let tree = Element::new(Kind::Label).set("content", 1);
        ring_push(&mut arena, layout, &describe(tree)).expect("a queued description");

        let policy = host_policy();
        let mut stream = L10Stream::new(layout, 4);
        let error = stream.drain_ring(&mut arena, &policy).unwrap_err();
        assert!(error.starts_with(LFI_RING_GENERATION), "{error}");

        // Tail past head is refused before any slot is read.
        let mut tampered = arena.clone();
        set_control_u64(&mut tampered, RING_TAIL, 2);
        let error = ring_pop(&mut tampered, layout, 3).unwrap_err();
        assert!(error.starts_with(LFI_RING_INDEX), "{error}");

        // A declared length past the slot is refused, not truncated.
        let mut overlong = arena.clone();
        let slot_start = RING_CONTROL_BYTES;
        overlong[slot_start..slot_start + 4].copy_from_slice(&4096u32.to_le_bytes());
        let error = ring_pop(&mut overlong, layout, 3).unwrap_err();
        assert!(error.starts_with(LFI_RING_SLOT_LENGTH), "{error}");

        // A page that is not a ring at all is refused.
        let mut plain = vec![0u8; layout.span()];
        let error = ring_pop(&mut plain, layout, 3).unwrap_err();
        assert!(error.starts_with(LFI_RING_CONTROL), "{error}");
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn host_frames_match_the_upstream_l9_encoder() {
        // Golden vectors produced by `Message::encode` in
        // `../australVM/safestos/cranelift/src/ipc.rs`. They pin the host's
        // TLV bytes to the encoder a `cps_worker` module uses, so a format
        // drift fails here instead of on a device.
        let describe = "4c46494d0101000175048500000003000000030500000070616e656c042200000001000000041900000002000000030300000067617001080000000800000000000000044b0000000100000004420000000300000003050000006c6162656c042600000001000000041d000000020000000307000000636f6e74656e7401080000000100000000000000040400000000000000";
        let patch = "4c46494d0101000275043c0000000200000001080000000100000000000000042600000001000000041d000000020000000307000000636f6e74656e7401080000000500000000000000";

        let tree = Element::new(Kind::Panel)
            .set("gap", 8)
            .child(Element::new(Kind::Label).set("content", 1));
        let describe_message = describe_message(&tree);
        assert_eq!(
            hex(&describe_message.encode().expect("a framed description")),
            describe
        );
        let patch_message = patch_message(&Patch {
            id: 1,
            set: vec![("content".to_string(), 5)],
        });
        assert_eq!(
            hex(&patch_message.encode().expect("a framed patch")),
            patch
        );

        let layout = RingLayout::new(4, 4096);
        let mut arena = vec![0u8; layout.span()];
        ring_init(&mut arena, layout, 7).expect("a ring page");
        ring_push(&mut arena, layout, &describe_message).expect("push describe");
        ring_push(&mut arena, layout, &patch_message).expect("push patch");
        // Control header prefix after two pushes: magic, version, head=2,
        // tail=0, slots=4, slot_bytes=4096, generation=7.
        assert_eq!(
            hex(&arena[..48]),
            "4c4649520100000002000000000000000000000000000000040000000000000000100000000000000700000000000000"
        );
        let first = ring_pop(&mut arena, layout, 7)
            .expect("pop from the ring")
            .expect("a queued description");
        let second = ring_pop(&mut arena, layout, 7)
            .expect("pop from the ring")
            .expect("a queued patch");
        assert_eq!(first, describe_message);
        assert_eq!(second, patch_message);
        assert!(ring_pop(&mut arena, layout, 7)
            .expect("an empty ring")
            .is_none());
    }

    #[test]
    fn a_patch_before_a_describe_or_for_an_unknown_node_is_refused() {
        let policy = host_policy();
        let layout = RingLayout::new(1, 512);
        let mut stream = L10Stream::new(layout, 1);
        let patch = patch_message(&Patch {
            id: 0,
            set: vec![("content".to_string(), 1)],
        });
        let error = stream.accept(&patch, &policy).unwrap_err();
        assert!(error.starts_with(LFI_UI_FRAME), "{error}");

        let tree = Element::new(Kind::Label).set("content", 1);
        stream
            .accept(&describe(tree), &policy)
            .expect("a mounted tree");
        let missing = patch_message(&Patch {
            id: 9,
            set: vec![("content".to_string(), 2)],
        });
        let error = stream.accept(&missing, &policy).unwrap_err();
        assert!(error.starts_with(LFI_UI_NODE), "{error}");
    }
}
