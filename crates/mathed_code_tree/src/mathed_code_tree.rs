use std::fmt;

const STORE_ROOT_MARKER: &str = "@STORE_ROOT@";
const SELF_MARKER: &str = "@SELF@";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpandContext {
    pub store_root: String,
    pub self_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeTrees {
    pub markdown: String,
    pub bash: Vec<String>,
    pub jupyter: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpandError {
    NulByte { at: usize },
    NulValue { field: &'static str },
    UnterminatedDirective { at: usize },
    InvalidName { at: usize },
    Malformed { at: usize },
    UnboundVariable { name: String, at: usize },
    UnboundBase { name: String, at: usize },
    CyclicDefinition { name: String },
}

impl fmt::Display for ExpandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExpandError::NulByte { at } => write!(formatter, "NUL byte at byte {at}"),
            ExpandError::NulValue { field } => write!(formatter, "{field} contains a NUL byte"),
            ExpandError::UnterminatedDirective { at } => {
                write!(formatter, "unterminated directive at byte {at}")
            }
            ExpandError::InvalidName { at } => write!(formatter, "invalid name at byte {at}"),
            ExpandError::Malformed { at } => write!(formatter, "malformed source at byte {at}"),
            ExpandError::UnboundVariable { name, at } => {
                write!(formatter, "unbound variable {name} at byte {at}")
            }
            ExpandError::UnboundBase { name, at } => {
                write!(formatter, "unbound base {name} at byte {at}")
            }
            ExpandError::CyclicDefinition { name } => {
                write!(formatter, "cyclic definition {name}")
            }
        }
    }
}

impl std::error::Error for ExpandError {}

pub fn esc_markdown(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(
            character,
            '\\' | '`'
                | '*'
                | '_'
                | '{'
                | '}'
                | '['
                | ']'
                | '('
                | ')'
                | '#'
                | '$'
                | '+'
                | '-'
                | '.'
                | '!'
                | '|'
                | '~'
                | '<'
                | '>'
                | '&'
        ) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

pub fn esc_bash(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('\'');
    for character in value.chars() {
        if character == '\'' {
            escaped.push_str("'\\''");
        } else {
            escaped.push(character);
        }
    }
    escaped.push('\'');
    escaped
}

pub fn esc_jupyter(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('\'');
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '\'' => escaped.push_str("\\'"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            other => escaped.push(other),
        }
    }
    escaped.push('\'');
    escaped
}

pub fn expand(source: &str, context: &ExpandContext) -> Result<CodeTrees, ExpandError> {
    if let Some(at) = source.find('\0') {
        return Err(ExpandError::NulByte { at });
    }
    if context.store_root.contains('\0') {
        return Err(ExpandError::NulValue {
            field: "store_root",
        });
    }
    if context.self_path.contains('\0') {
        return Err(ExpandError::NulValue {
            field: "self_path",
        });
    }

    let mut parser = Parser::default();
    let mut scope = Vec::new();
    let items = parser.parse_items(source, None, &mut scope)?;
    reject_cycles(&parser.definitions, &parser.references)?;

    let mut memo: Vec<[Option<String>; 3]> = vec![[None, None, None]; parser.definitions.len()];
    let markdown = render_items(
        &parser.definitions,
        context,
        &mut memo,
        &items,
        Plugin::Markdown,
    );
    let mut bash = Vec::new();
    let mut jupyter = Vec::new();
    for item in &items {
        match item {
            Item::Exec(body) => bash.push(render_items(
                &parser.definitions,
                context,
                &mut memo,
                body,
                Plugin::Bash,
            )),
            Item::Kernel(body) => jupyter.push(render_items(
                &parser.definitions,
                context,
                &mut memo,
                body,
                Plugin::Jupyter,
            )),
            _ => {}
        }
    }

    Ok(CodeTrees {
        markdown,
        bash,
        jupyter,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Item<'a> {
    Text(&'a str),
    Var(usize),
    StoreRoot,
    SelfPath,
    Exec(Vec<Item<'a>>),
    Kernel(Vec<Item<'a>>),
}

#[derive(Debug, Clone)]
struct Definition<'a> {
    name: String,
    body: Vec<Item<'a>>,
}

#[derive(Default)]
struct Parser<'a> {
    definitions: Vec<Definition<'a>>,
    references: Vec<Vec<usize>>,
}

enum Step<'a> {
    Plain(usize),
    Skip(usize),
    Item(usize, Item<'a>),
}

impl<'a> Parser<'a> {
    fn parse_items(
        &mut self,
        text: &'a str,
        owner: Option<usize>,
        scope: &mut Vec<(String, usize)>,
    ) -> Result<Vec<Item<'a>>, ExpandError> {
        let mut items = Vec::new();
        let mut text_start = 0usize;
        let mut position = 0usize;

        while let Some(rest) = text.get(position..) {
            let Some(character) = rest.chars().next() else {
                break;
            };
            let step = if let Some(after) = rest.strip_prefix("\\def{") {
                Step::Skip(self.parse_definition(text, position, rest, "\\def{", after, scope)?)
            } else if let Some(after) = rest.strip_prefix("\\template{") {
                Step::Skip(self.parse_definition(
                    text,
                    position,
                    rest,
                    "\\template{",
                    after,
                    scope,
                )?)
            } else if let Some(after) = rest.strip_prefix("\\var{") {
                let (next, id) = self.parse_variable(position, "\\var{", after, scope, owner)?;
                Step::Item(next, Item::Var(id))
            } else if let Some(after) = rest.strip_prefix("\\base{") {
                let (next, item) = parse_base(position, "\\base{", after)?;
                Step::Item(next, item)
            } else if rest.starts_with("\\exec{") {
                let (next, body) = self.parse_block(text, position, "\\exec{", scope, owner)?;
                Step::Item(next, Item::Exec(body))
            } else if rest.starts_with("\\kernel{") {
                let (next, body) = self.parse_block(text, position, "\\kernel{", scope, owner)?;
                Step::Item(next, Item::Kernel(body))
            } else if rest.starts_with(STORE_ROOT_MARKER) {
                Step::Item(position + STORE_ROOT_MARKER.len(), Item::StoreRoot)
            } else if rest.starts_with(SELF_MARKER) {
                Step::Item(position + SELF_MARKER.len(), Item::SelfPath)
            } else {
                Step::Plain(position + character.len_utf8())
            };

            match step {
                Step::Plain(next) => position = next,
                Step::Skip(next) => {
                    push_text(&mut items, text, text_start, position)?;
                    text_start = next;
                    position = next;
                }
                Step::Item(next, item) => {
                    push_text(&mut items, text, text_start, position)?;
                    items.push(item);
                    text_start = next;
                    position = next;
                }
            }
        }

        push_text(&mut items, text, text_start, text.len())?;
        Ok(items)
    }

    fn parse_definition(
        &mut self,
        text: &'a str,
        position: usize,
        rest: &str,
        prefix: &str,
        after: &str,
        scope: &mut Vec<(String, usize)>,
    ) -> Result<usize, ExpandError> {
        let Some(close_name) = after.find('}') else {
            return Err(ExpandError::UnterminatedDirective { at: position });
        };
        let Some(name) = after.get(..close_name) else {
            return Err(ExpandError::Malformed { at: position });
        };
        if !is_valid_name(name) {
            return Err(ExpandError::InvalidName { at: position });
        }
        let after_name_offset = prefix.len() + close_name + 1;
        let Some(after_name) = rest.get(after_name_offset..) else {
            return Err(ExpandError::UnterminatedDirective { at: position });
        };
        if !after_name.starts_with('{') {
            return Err(ExpandError::UnterminatedDirective { at: position });
        }
        let body_open = position + after_name_offset;
        let body_close = find_closing_brace(text, body_open)?;
        let Some(body_text) = text.get(body_open + 1..body_close) else {
            return Err(ExpandError::Malformed { at: body_open });
        };

        let id = self.definitions.len();
        self.definitions.push(Definition {
            name: name.to_string(),
            body: Vec::new(),
        });
        self.references.push(Vec::new());
        scope.push((name.to_string(), id));

        let mut body_scope = scope.clone();
        let body = self.parse_items(body_text, Some(id), &mut body_scope)?;
        if let Some(definition) = self.definitions.get_mut(id) {
            definition.body = body;
        }
        Ok(body_close + 1)
    }

    fn parse_variable(
        &mut self,
        position: usize,
        prefix: &str,
        after: &str,
        scope: &[(String, usize)],
        owner: Option<usize>,
    ) -> Result<(usize, usize), ExpandError> {
        let Some(close_name) = after.find('}') else {
            return Err(ExpandError::UnterminatedDirective { at: position });
        };
        let Some(name) = after.get(..close_name) else {
            return Err(ExpandError::Malformed { at: position });
        };
        if !is_valid_name(name) {
            return Err(ExpandError::InvalidName { at: position });
        }
        let Some((_, id)) = scope.iter().rev().find(|(bound, _)| bound == name) else {
            return Err(ExpandError::UnboundVariable {
                name: name.to_string(),
                at: position,
            });
        };
        let id = *id;
        if let Some(owner) = owner {
            if let Some(references) = self.references.get_mut(owner) {
                references.push(id);
            }
        }
        Ok((position + prefix.len() + close_name + 1, id))
    }

    fn parse_block(
        &mut self,
        text: &'a str,
        position: usize,
        prefix: &str,
        scope: &[(String, usize)],
        owner: Option<usize>,
    ) -> Result<(usize, Vec<Item<'a>>), ExpandError> {
        let body_open = position + prefix.len() - 1;
        let body_close = find_closing_brace(text, body_open)?;
        let Some(body_text) = text.get(body_open + 1..body_close) else {
            return Err(ExpandError::Malformed { at: body_open });
        };
        let mut body_scope = scope.to_vec();
        let body = self.parse_items(body_text, owner, &mut body_scope)?;
        Ok((body_close + 1, body))
    }
}

fn parse_base(
    position: usize,
    prefix: &str,
    after: &str,
) -> Result<(usize, Item<'static>), ExpandError> {
    let Some(close_name) = after.find('}') else {
        return Err(ExpandError::UnterminatedDirective { at: position });
    };
    let Some(name) = after.get(..close_name) else {
        return Err(ExpandError::Malformed { at: position });
    };
    if !is_valid_name(name) {
        return Err(ExpandError::InvalidName { at: position });
    }
    let item = match name {
        "STORE_ROOT" => Item::StoreRoot,
        "SELF" => Item::SelfPath,
        _ => {
            return Err(ExpandError::UnboundBase {
                name: name.to_string(),
                at: position,
            });
        }
    };
    Ok((position + prefix.len() + close_name + 1, item))
}

fn is_valid_name(name: &str) -> bool {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.')
        })
}

fn find_closing_brace(text: &str, open: usize) -> Result<usize, ExpandError> {
    let Some(rest) = text.get(open..) else {
        return Err(ExpandError::UnterminatedDirective { at: open });
    };
    if !rest.starts_with('{') {
        return Err(ExpandError::UnterminatedDirective { at: open });
    }
    let mut depth = 0usize;
    for (offset, character) in rest.char_indices() {
        match character {
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Ok(open + offset);
                }
            }
            _ => {}
        }
    }
    Err(ExpandError::UnterminatedDirective { at: open })
}

fn push_text<'a>(
    items: &mut Vec<Item<'a>>,
    text: &'a str,
    start: usize,
    end: usize,
) -> Result<(), ExpandError> {
    if start >= end {
        return Ok(());
    }
    let Some(slice) = text.get(start..end) else {
        return Err(ExpandError::Malformed { at: start });
    };
    items.push(Item::Text(slice));
    Ok(())
}

#[derive(Clone, Copy)]
enum Visit {
    New,
    Active,
    Done,
}

fn reject_cycles(definitions: &[Definition<'_>], references: &[Vec<usize>]) -> Result<(), ExpandError> {
    let mut states = vec![Visit::New; definitions.len()];
    for root in 0..definitions.len() {
        if !matches!(states.get(root), Some(Visit::New)) {
            continue;
        }
        if let Some(state) = states.get_mut(root) {
            *state = Visit::Active;
        }
        let mut stack = vec![(root, 0usize)];
        while let Some((node, next)) = stack.pop() {
            let edges = references.get(node).map(Vec::as_slice).unwrap_or(&[]);
            if let Some(&child) = edges.get(next) {
                stack.push((node, next + 1));
                match states.get(child) {
                    Some(Visit::New) => {
                        if let Some(state) = states.get_mut(child) {
                            *state = Visit::Active;
                        }
                        stack.push((child, 0));
                    }
                    Some(Visit::Active) => {
                        let name = definitions
                            .get(child)
                            .map(|definition| definition.name.clone())
                            .unwrap_or_default();
                        return Err(ExpandError::CyclicDefinition { name });
                    }
                    _ => {}
                }
            } else if let Some(state) = states.get_mut(node) {
                *state = Visit::Done;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Plugin {
    Markdown,
    Bash,
    Jupyter,
}

impl Plugin {
    fn index(self) -> usize {
        match self {
            Plugin::Markdown => 0,
            Plugin::Bash => 1,
            Plugin::Jupyter => 2,
        }
    }

    fn escape(self, value: &str) -> String {
        match self {
            Plugin::Markdown => esc_markdown(value),
            Plugin::Bash => esc_bash(value),
            Plugin::Jupyter => esc_jupyter(value),
        }
    }
}

fn render_items(
    definitions: &[Definition<'_>],
    context: &ExpandContext,
    memo: &mut Vec<[Option<String>; 3]>,
    items: &[Item<'_>],
    plugin: Plugin,
) -> String {
    let mut output = String::new();
    for item in items {
        match item {
            Item::Text(text) => output.push_str(text),
            Item::Var(id) => output.push_str(&render_definition(
                definitions,
                context,
                memo,
                *id,
                plugin,
            )),
            Item::StoreRoot => output.push_str(&plugin.escape(&context.store_root)),
            Item::SelfPath => output.push_str(&plugin.escape(&context.self_path)),
            Item::Exec(_) | Item::Kernel(_) => {}
        }
    }
    output
}

fn render_definition(
    definitions: &[Definition<'_>],
    context: &ExpandContext,
    memo: &mut Vec<[Option<String>; 3]>,
    id: usize,
    plugin: Plugin,
) -> String {
    let index = plugin.index();
    if let Some(Some(cached)) = memo.get(id).and_then(|slots| slots.get(index)) {
        return cached.clone();
    }
    let Some(definition) = definitions.get(id) else {
        return String::new();
    };
    let rendered = render_items(definitions, context, memo, &definition.body, plugin);
    if let Some(slots) = memo.get_mut(id) {
        slots[index] = Some(rendered.clone());
    }
    rendered
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn expands_markdown_bash_and_jupyter_trees() {
        let source = concat!(
            r"\def{name}{Suzuri}",
            r"\def{command}{echo \var{name} --version}",
            "# \\var{name}\n",
            r"\exec{\var{command}}",
            r"\kernel{print(\var{name})}",
        );
        let trees = expand(source, &ExpandContext::default());
        assert_eq!(
            trees,
            Ok(CodeTrees {
                markdown: "# Suzuri\n".to_string(),
                bash: vec!["echo Suzuri --version".to_string()],
                jupyter: vec!["print(Suzuri)".to_string()],
            })
        );
    }

    #[test]
    fn escapes_values_for_each_plugin() {
        let context = ExpandContext {
            store_root: "*bold* $(touch x); 'q'; <script>".to_string(),
            self_path: "plain/path".to_string(),
        };
        let source = concat!(
            r"@STORE_ROOT@ @SELF@",
            r"\exec{echo @STORE_ROOT@}",
            r"\kernel{run(@STORE_ROOT@)}",
        );
        let trees = expand(source, &context);
        let Ok(trees) = trees else {
            panic!("expected expansion, got {trees:?}");
        };
        assert_eq!(
            trees.markdown,
            r"\*bold\* \$\(touch x\); 'q'; \<script\> plain/path"
        );
        assert_eq!(
            trees.bash,
            vec![r"echo '*bold* $(touch x); '\''q'\''; <script>'".to_string()]
        );
        assert_eq!(
            trees.jupyter,
            vec![r"run('*bold* $(touch x); \'q\'; <script>')".to_string()]
        );
    }

    #[test]
    fn shadowing_keeps_old_bindings_and_scopes_definitions() {
        let shadowed = concat!(
            r"\def{x}{outer}",
            r"\def{uses}{\var{x}}",
            r"\def{x}{inner}",
            r"\var{uses}/\var{x}",
        );
        let trees = expand(shadowed, &ExpandContext::default());
        let Ok(trees) = trees else {
            panic!("expected expansion, got {trees:?}");
        };
        assert_eq!(trees.markdown, "outer/inner");

        let nested = r"\def{outer}{\def{inner}{hidden}\var{inner}}\var{outer}";
        let trees = expand(nested, &ExpandContext::default());
        let Ok(trees) = trees else {
            panic!("expected expansion, got {trees:?}");
        };
        assert_eq!(trees.markdown, "hidden");

        let leaked = r"\def{outer}{\def{inner}{hidden}\var{inner}}\var{outer} \var{inner}";
        assert!(matches!(
            expand(leaked, &ExpandContext::default()),
            Err(ExpandError::UnboundVariable { .. })
        ));
    }

    #[test]
    fn rejects_unbound_variables_and_bases_before_plugins() {
        assert!(matches!(
            expand(r"\exec{echo \var{missing}}", &ExpandContext::default()),
            Err(ExpandError::UnboundVariable { .. })
        ));
        assert!(matches!(
            expand(r"\kernel{run(\var{missing})}", &ExpandContext::default()),
            Err(ExpandError::UnboundVariable { .. })
        ));
        assert!(matches!(
            expand(r"\base{unknown}", &ExpandContext::default()),
            Err(ExpandError::UnboundBase { .. })
        ));
    }

    #[test]
    fn rejects_self_and_mutual_cycles() {
        assert_eq!(
            expand(r"\def{loop}{\var{loop}}\var{loop}", &ExpandContext::default()),
            Err(ExpandError::CyclicDefinition {
                name: "loop".to_string()
            })
        );
        assert_eq!(
            expand(
                r"\def{outer}{\def{inner}{\var{outer}}\var{inner}}\var{outer}",
                &ExpandContext::default()
            ),
            Err(ExpandError::CyclicDefinition {
                name: "outer".to_string()
            })
        );
    }

    #[test]
    fn replaces_store_markers_per_plugin() {
        let context = ExpandContext {
            store_root: "/data/user/0/app/files/s/slot".to_string(),
            self_path: "/data/user/0/app/files/s/slot/bin/tool".to_string(),
        };
        let source = concat!(
            r"\def{path}{@SELF@}",
            r"root=@STORE_ROOT@ self=\base{SELF}",
            r"\exec{run @STORE_ROOT@ \var{path}}",
            r"\kernel{open(\base{SELF})}",
            r"\exec{run \var{path}}",
        );
        let trees = expand(source, &context);
        let Ok(trees) = trees else {
            panic!("expected expansion, got {trees:?}");
        };
        assert_eq!(
            trees.markdown,
            "root=/data/user/0/app/files/s/slot self=/data/user/0/app/files/s/slot/bin/tool"
        );
        assert_eq!(
            trees.bash,
            vec![
                "run '/data/user/0/app/files/s/slot' '/data/user/0/app/files/s/slot/bin/tool'"
                    .to_string(),
                "run '/data/user/0/app/files/s/slot/bin/tool'".to_string(),
            ]
        );
        assert_eq!(
            trees.jupyter,
            vec!["open('/data/user/0/app/files/s/slot/bin/tool')".to_string()]
        );
    }

    #[test]
    fn rejects_malformed_input() {
        assert!(matches!(
            expand(r"\def{broken}{\var{x}", &ExpandContext::default()),
            Err(ExpandError::UnterminatedDirective { .. })
        ));
        assert!(matches!(
            expand(r"\var{}", &ExpandContext::default()),
            Err(ExpandError::InvalidName { .. })
        ));
        assert!(matches!(
            expand("hello\0world", &ExpandContext::default()),
            Err(ExpandError::NulByte { .. })
        ));
        let context = ExpandContext {
            store_root: "/tmp/\0bad".to_string(),
            self_path: String::new(),
        };
        assert!(matches!(
            expand(r"text", &context),
            Err(ExpandError::NulValue { .. })
        ));
        assert_eq!(
            expand(r"\unknown{command} stays text", &ExpandContext::default()),
            Ok(CodeTrees {
                markdown: r"\unknown{command} stays text".to_string(),
                bash: Vec::new(),
                jupyter: Vec::new(),
            })
        );
    }

    #[test]
    fn expands_a_thousand_substitutions() {
        let context = ExpandContext {
            store_root: "/data/user/0/app/files/s/slot".to_string(),
            self_path: "/data/user/0/app/files/s/slot/bin/tool".to_string(),
        };
        let mut source =
            String::from(r"\def{label}{Suzuri math}\def{block}{\var{label} terminal $a^2+b^2=c^2$}");
        for index in 0..1000 {
            source.push_str(r"\var{block} ");
            source.push_str(&index.to_string());
            source.push('\n');
        }
        source.push_str("\\exec{echo \\var{label}}\n\\kernel{print(\\var{label})}");

        let start = Instant::now();
        let trees = expand(&source, &context);
        let elapsed = start.elapsed();
        let Ok(trees) = trees else {
            panic!("expected expansion, got {trees:?}");
        };
        assert_eq!(trees.markdown.matches("Suzuri math terminal").count(), 1000);
        assert_eq!(trees.bash, vec!["echo Suzuri math".to_string()]);
        assert_eq!(trees.jupyter, vec!["print(Suzuri math)".to_string()]);
        eprintln!("1000 substitutions expanded in {elapsed:?}");
        assert!(
            elapsed < Duration::from_secs(2),
            "expansion took {elapsed:?}"
        );
    }
}
