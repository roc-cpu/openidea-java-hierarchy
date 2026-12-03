//! Java 方法的父子类跳转，以及按接收者类型精确跳转同名方法。
//!
//! 跳转关系全部在后台索引里发布，由宿主直接解析，编辑时不再让插件去搜索项目。
//! 方法以 `全限定类名#方法名/参数个数` 为 key 发布定义。向上箭头、向下箭头和 Spring Bean
//! 图标是带前缀的 marker：宿主先找同 key 的定义，找不到时把第一个 `#` 之前的部分按
//! 别名改写后再找。调用点和注入字段发布引用 key，Go to Declaration 只命中对应方法。
//! 补全项使用 `!` 前缀，排在语言服务结果之前。

use openidea_plugin::indexing::{Alias, Anchor, Document as IndexDocument, DocumentIndexer, Edges};
use openidea_plugin::providers::{CompletionItem, CompletionKind, Document, Providers};
use openidea_plugin::{Error, Invocation, Plugin, Position, Project, Range, host, register_plugin};

/// 补全一次最多读取的声明文件数，编辑器回调超过 50ms 的结果会被丢弃。
const MAX_TYPE_FILES: usize = 8;

#[derive(Default)]
pub struct Hierarchy;

impl Plugin for Hierarchy {
    fn run_command(&mut self, id: &str, _ctx: &Invocation, _arg: Option<&str>) -> Result<Option<String>, Error> {
        Err(format!("unknown command {id}").into())
    }
}

register_plugin!(Hierarchy, providers, indexing);

#[derive(Clone, Debug, PartialEq, Eq)]
struct TypeDecl {
    name: String,
    kind: TypeKind,
    /// 类或接口名的范围。
    name_range: Range,
    parents: Vec<String>,
    methods: Vec<MethodDecl>,
    annotations: Vec<String>,
    fields: Vec<FieldDecl>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FieldDecl {
    name: String,
    name_range: Range,
    type_name: String,
    annotations: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TypeKind {
    Class,
    Interface,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MethodDecl {
    name: String,
    name_range: Range,
    parameters: usize,
    /// 形如 `(User user, String id)`，供补全显示。
    parameter_text: String,
    annotations: Vec<String>,
    bean: bool,
    return_type: String,
    /// 会重写父类的方法：不是构造函数，也不是 `private` 或 `static`。
    overriding: bool,
    /// 可能被重写的方法：`overriding` 且不是 `final`。
    overridable: bool,
    /// 整个声明占用的范围，用来判断调用点所在的方法。
    range: Range,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Call {
    name: String,
    name_range: Range,
    parameters: usize,
    /// 点号前的表达式，可能是类型名或变量名。
    receiver: String,
}

struct FileModel {
    package: String,
    imports: Vec<(String, String)>,
    types: Vec<TypeDecl>,
    calls: Vec<Call>,
}

impl DocumentIndexer for Hierarchy {
    fn index(&mut self, doc: &IndexDocument) -> Edges {
        let model = parse_java(&doc.text);
        let mut edges = Edges::default();
        for ty in &model.types {
            let owner = qualify(&model.package, &ty.name);
            let parents: Vec<String> = ty.parents.iter().filter_map(|parent| resolve_type_name(&model, parent)).collect();
            // 父类方法上的向下箭头以 `all.<父类>#成员` 为 key。每个子类为它的父类登记两条别名：
            // 一条指向 `sub.<父类>#成员`，那里的定义是直接重写该方法的方法，一次查找全部列出；
            // 另一条指向 `all.<本类>#成员`，让同一个箭头继续沿子类往下找，间接的实现也能找到。
            for parent in &parents {
                edges.aliases.push(alias(&format!("all.{parent}#"), &format!("sub.{parent}#")));
                edges.aliases.push(alias(&format!("all.{parent}#"), &format!("all.{owner}#")));
            }
            // 子类方法上的向上箭头是 `super.<父类>#成员`，经父类自己发布的别名落到父类的方法定义。
            edges.aliases.push(alias(&format!("super.{owner}#"), &format!("{owner}#")));
            // 本类没有声明的方法沿 `<父类>#` 的别名继续向上找，继承来的成员也能跳转。
            for parent in &parents {
                edges.aliases.push(alias(&format!("{owner}#"), &format!("{parent}#")));
            }
            for method in &ty.methods {
                let key = method_key(&owner, &method.name, method.parameters);
                edges.definitions.push(anchor(&key, method.name_range));
                if method.overriding {
                    for parent in &parents {
                        let parent_key = method_key(parent, &method.name, method.parameters);
                        edges.references.push(anchor(&parent_key, method.name_range));
                        edges.markers.push(anchor(&format!("super.{parent_key}"), method.name_range));
                        edges.definitions.push(anchor(&format!("sub.{parent_key}"), method.name_range));
                    }
                    if method.overridable {
                        edges.markers.push(anchor(&format!("all.{key}"), method.name_range));
                    }
                }
                if method.bean && !method.return_type.is_empty() {
                    if let Some(qualified) = resolve_type_name(&model, &method.return_type) {
                        edges.definitions.push(position(&format!("bean.{qualified}#bean"), method.name_range.start));
                    }
                }
            }
            // 注入字段的图标以 `bean.<类型>#bean` 为 key：先找这个类型的 Bean，找不到时经别名落到
            // `type.<类型>#bean` 的声明上，再沿子类继续找，间接实现的 Bean 也能找到。
            edges.definitions.push(anchor(&format!("type.{owner}#bean"), ty.name_range));
            edges.aliases.push(alias(&format!("bean.{owner}#"), &format!("type.{owner}#")));
            for parent in &parents {
                edges.aliases.push(alias(&format!("bean.{parent}#"), &format!("bean.{owner}#")));
            }
            if is_bean(&ty.annotations) {
                // 带注解的类是它自身类型的 Bean，也是它父类类型的 Bean。
                edges.definitions.push(anchor(&format!("bean.{owner}#bean"), ty.name_range));
                for parent in &parents {
                    edges.definitions.push(position(&format!("bean.{parent}#bean"), ty.name_range.start));
                }
            }
            for field in &ty.fields {
                if !is_injection(&field.annotations) {
                    continue;
                }
                let Some(owner) = resolve_type_name(&model, &field.type_name) else { continue };
                // 只发布 marker，不发布引用：marker 不参与 Find Usages 和重命名，字段名不会和类名连在一起。
                edges.markers.push(anchor(&format!("bean.{owner}#bean"), field.name_range));
            }
        }
        for call in &model.calls {
            let Some(owner) = receiver_type(&model, call.name_range.start, &call.receiver) else { continue };
            edges.references.push(anchor(&method_key(&owner, &call.name, call.parameters), call.name_range));
        }
        edges
    }
}

impl Providers for Hierarchy {
    fn completion(&mut self, doc: &Document, at: Position, _trigger: Option<&str>) -> Vec<CompletionItem> {
        let Some(call) = call_being_typed(&doc.text, at) else { return Vec::new() };
        let model = parse_java(&doc.text);
        let Some(owner) = receiver_type(&model, at, &call.receiver) else { return Vec::new() };
        let Some(project) = host::project_of(&doc.path) else { return Vec::new() };
        methods_named(&project, &owner, &call.name)
            .into_iter()
            .map(|(path, method)| {
                let label = format!("精确 {}#{}{}", owner, method.name, param_label(&method.parameter_text));
                let mut item = CompletionItem::new(&label, CompletionKind::Method);
                item.detail = Some(file_name(&path));
                item.insert_text = method.name.clone();
                item.filter_text = Some(method.name.clone());
                item.sort_text = Some(format!("!{}", method.name));
                item.replace = Some(call.name_range);
                item.documentation = Some(format!("按接收者类型 `{owner}` 匹配，不会列出其他同名方法。"));
                item
            })
            .collect()
    }
}

fn parse_field(cursor: &mut Cursor) -> Option<FieldDecl> {
    let saved = snapshot(cursor);
    let mut annotations = Vec::new();
    let mut tokens = Vec::new();
    let mut name_end = cursor.position();
    loop {
        cursor.skip_gap();
        if cursor.rest().starts_with('@') {
            cursor.bump();
            let name = read_dotted(cursor);
            let simple = name.rsplit('.').next().unwrap_or(&name).to_owned();
            if cursor.rest().starts_with('(') {
                skip_balanced(cursor);
            }
            if is_injection(&[simple.clone()]) || is_bean_name(&simple) {
                annotations.push(simple);
            }
            continue;
        }
        if cursor.rest().starts_with(';') || cursor.rest().starts_with('=') {
            break;
        }
        if cursor.rest().starts_with(['(', '{', '}']) || cursor.rest().is_empty() {
            restore(cursor, saved);
            return None;
        }
        let token = read_token(cursor)?;
        if token.starts_with('@') {
            continue;
        }
        if is_injection(&[token.clone()]) || is_bean_name(&token) {
            annotations.push(token);
        } else {
            tokens.push(token);
            name_end = cursor.position();
        }
        if tokens.len() > 8 {
            restore(cursor, saved);
            return None;
        }
    }
    if annotations.is_empty() || tokens.len() < 2 {
        restore(cursor, saved);
        return None;
    }
    let name = tokens.pop()?;
    let type_name = tokens.pop()?;
    if !is_ident(&name) || !is_ident(&type_name) {
        restore(cursor, saved);
        return None;
    }
    // 位置取在字段名之后、跳过 `=` 前的空白之前，否则带初始值的字段会偏移。
    let name_range = Range::new(shift_back(name_end, &name), name_end);
    while !cursor.rest().is_empty() && !cursor.rest().starts_with(';') {
        cursor.bump();
    }
    if cursor.rest().starts_with(';') {
        cursor.bump();
    }
    Some(FieldDecl { name, name_range, type_name, annotations })
}

fn annotations_in(header: &str) -> Vec<String> {
    header.split('@').skip(1).filter_map(|part| {
        let name = part.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next()?;
        let simple = name.rsplit('.').next().unwrap_or(name);
        is_bean_name(simple).then(|| simple.to_owned())
    }).collect()
}

fn is_bean_name(name: &str) -> bool {
    matches!(name, "Component" | "Service" | "Repository" | "Controller" | "RestController" | "Configuration" | "Bean")
}

fn is_bean(annotations: &[String]) -> bool {
    annotations.iter().any(|name| is_bean_name(name))
}

fn is_injection(annotations: &[String]) -> bool {
    annotations.iter().any(|name| matches!(name.as_str(), "Autowired" | "Inject" | "Resource"))
}

fn anchor(key: &str, range: Range) -> Anchor {
    Anchor { key: key.into(), range }
}

/// 只用来跳转的定义。范围是空的，不覆盖任何名字，所以不会成为 Find Usages 或重命名的范围。
fn position(key: &str, at: Position) -> Anchor {
    Anchor { key: key.into(), range: Range::new(at, at) }
}

/// 让 key `prefix` 加成员名解析到 `target` 加成员名。
fn alias(prefix: &str, target: &str) -> Alias {
    Alias { prefix: prefix.into(), target: target.into() }
}

fn method_key(owner: &str, name: &str, parameters: usize) -> String {
    format!("{owner}#{name}/{parameters}")
}

/// `owner` 的声明文件里名字以 `prefix` 开头的方法。声明文件通过宿主的符号索引定位，
/// 不搜索整个项目。
fn methods_named(project: &Project, owner: &str, prefix: &str) -> Vec<(String, MethodDecl)> {
    let simple = simple_name(owner);
    let mut found = Vec::new();
    let mut read: Vec<String> = Vec::new();
    for symbol in project.symbols(simple, 50).unwrap_or_default() {
        if read.len() >= MAX_TYPE_FILES {
            break;
        }
        if symbol.name != simple || read.contains(&symbol.location.path) {
            continue;
        }
        let Ok(text) = read_project(project, &symbol.location.path) else { continue };
        read.push(symbol.location.path.clone());
        let model = parse_java(&text);
        for ty in &model.types {
            if qualify(&model.package, &ty.name) != owner && ty.name != owner {
                continue;
            }
            for method in &ty.methods {
                if method.name.starts_with(prefix) {
                    found.push((symbol.location.path.clone(), method.clone()));
                }
            }
            // 一个全限定名只对应一个声明，找到后就不再读其他文件。
            return found;
        }
    }
    found
}

fn read_project(project: &Project, path: &str) -> Result<String, Error> {
    if let Ok(text) = project.read_file(path) {
        return Ok(text);
    }
    let root = project.root()?;
    let relative = path.strip_prefix(&root).unwrap_or(path).trim_start_matches('/');
    project.read_file(relative)
}

fn qualify(package: &str, name: &str) -> String {
    if package.is_empty() { name.to_owned() } else { format!("{package}.{name}") }
}

fn simple_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn param_label(parameter_text: &str) -> String {
    let inner = parameter_text.trim().trim_start_matches('(').trim_end_matches(')');
    format!("({inner})")
}

fn file_name(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_owned()
}

/// 点号前的表达式是所在方法的参数、注入字段或类型名时，返回它的全限定类型，其余调用交给语言服务。
fn receiver_type(model: &FileModel, at: Position, receiver: &str) -> Option<String> {
    // 带点号的表达式分不清是字段链还是限定类型名。
    if receiver.contains('.') {
        return None;
    }
    let declared = method_at(model, at)
        .and_then(|method| parameter_type(&method.parameter_text, receiver))
        .or_else(|| field_type(model, receiver));
    if let Some(declared) = declared {
        return resolve_type_name(model, &declared);
    }
    // 没有声明过的名字，按 Java 命名习惯只把大写开头的当作类型名。
    receiver.starts_with(|c: char| c.is_ascii_uppercase()).then(|| resolve_type_name(model, receiver)).flatten()
}

/// 位置 `at` 所在的方法。
fn method_at<'a>(model: &'a FileModel, at: Position) -> Option<&'a MethodDecl> {
    model.types.iter().flat_map(|ty| ty.methods.iter()).find(|method| contains(method.range, at))
}

fn contains(range: Range, at: Position) -> bool {
    range.start <= at && at <= range.end
}

fn resolve_type_name(model: &FileModel, name: &str) -> Option<String> {
    if name.contains('.') {
        return Some(name.to_owned());
    }
    if let Some((_, qualified)) = model.imports.iter().find(|(simple, _)| simple == name) {
        return Some(qualified.clone());
    }
    if model.types.iter().any(|ty| ty.name == name) {
        return Some(qualify(&model.package, name));
    }
    if model.package.is_empty() { Some(name.to_owned()) } else { Some(qualify(&model.package, name)) }
}

struct Cursor<'a> {
    text: &'a str,
    byte: usize,
    line: u32,
    character: u32,
}

impl<'a> Cursor<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, byte: 0, line: 0, character: 0 }
    }

    fn rest(&self) -> &'a str {
        &self.text[self.byte..]
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.rest().chars().next()?;
        self.byte += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
            self.character = 0;
        } else {
            self.character += ch.len_utf16() as u32;
        }
        Some(ch)
    }

    fn position(&self) -> Position {
        Position::new(self.line, self.character)
    }

    fn skip_gap(&mut self) {
        loop {
            let rest = self.rest();
            if rest.starts_with("//") {
                while let Some(ch) = self.bump() {
                    if ch == '\n' { break; }
                }
            } else if rest.starts_with("/*") {
                self.bump();
                self.bump();
                while self.rest().chars().next().is_some() && !self.rest().starts_with("*/") {
                    self.bump();
                }
                self.bump();
                self.bump();
            } else if rest.starts_with(|c: char| c.is_whitespace()) {
                self.bump();
            } else if rest.starts_with('"') || rest.starts_with('\'') {
                let quote = self.bump().unwrap();
                while let Some(ch) = self.bump() {
                    if ch == '\\' {
                        self.bump();
                    } else if ch == quote || ch == '\n' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }
}

fn parse_java(text: &str) -> FileModel {
    let mut cursor = Cursor::new(text);
    let mut model = FileModel { package: String::new(), imports: Vec::new(), types: Vec::new(), calls: Vec::new() };
    cursor.skip_gap();
    if cursor.rest().starts_with("package ") || cursor.rest().starts_with("package\n") {
        skip_word(&mut cursor, "package");
        cursor.skip_gap();
        model.package = read_dotted(&mut cursor);
        skip_word(&mut cursor, ";");
    }
    loop {
        cursor.skip_gap();
        if cursor.rest().is_empty() {
            break;
        }
        if cursor.rest().starts_with("import ") {
            skip_word(&mut cursor, "import");
            cursor.skip_gap();
            if cursor.rest().starts_with("static ") {
                skip_word(&mut cursor, "static");
                cursor.skip_gap();
            }
            let imported = read_dotted(&mut cursor);
            if let Some(simple) = imported.rsplit('.').next() {
                if simple != "*" {
                    model.imports.push((simple.to_owned(), imported));
                }
            }
            skip_word(&mut cursor, ";");
            continue;
        }
        if let Some(ty) = parse_type(&mut cursor, &mut model.calls) {
            model.types.push(ty);
        } else if cursor.bump().is_none() {
            break;
        }
    }
    model
}

fn parse_type(cursor: &mut Cursor, calls: &mut Vec<Call>) -> Option<TypeDecl> {
    let start = cursor.byte;
    let header = read_until_brace(cursor)?;
    let (kind, _, parents) = type_header(&header)?;
    let type_name = name_from_header(&header)?;
    let name_byte = header_name_byte(cursor.text, start, &header)?;
    let saved = snapshot(cursor);
    *cursor = cursor_at(cursor.text, name_byte);
    let name_range = word_range(cursor);
    restore(cursor, saved);
    let annotations = annotations_in(&header);
    let mut methods = Vec::new();
    let mut fields = Vec::new();
    let mut depth = 1u32;
    while depth > 0 && !cursor.rest().is_empty() {
        cursor.skip_gap();
        if cursor.rest().starts_with('{') {
            cursor.bump();
            depth += 1;
            continue;
        }
        if cursor.rest().starts_with('}') {
            cursor.bump();
            depth -= 1;
            continue;
        }
        if depth == 1 {
            if let Some(mut method) = parse_method(cursor, calls) {
                // 构造函数不参与重写。
                method.overriding &= method.name != type_name;
                method.overridable &= method.overriding;
                methods.push(method);
                continue;
            }
            if let Some(field) = parse_field(cursor) {
                fields.push(field);
                continue;
            }
        }
        if cursor.rest().starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
            let before = cursor.byte;
            if scan_call(cursor, calls) {
                continue;
            }
            if cursor.byte == before {
                cursor.bump();
            }
        } else if cursor.bump().is_none() {
            break;
        }
    }
    Some(TypeDecl { name: type_name, kind, name_range, parents, methods, annotations, fields })
}

fn parse_method(cursor: &mut Cursor, calls: &mut Vec<Call>) -> Option<MethodDecl> {
    let saved = snapshot(cursor);
    let mut annotations = Vec::new();
    // 开头的注解连同参数一起跳过，否则带参数的注解会被当成方法名，它的括号会被当成参数列表。
    while cursor.rest().starts_with('@') {
        cursor.bump();
        let name = read_dotted(cursor);
        let simple = name.rsplit('.').next().unwrap_or(&name).to_owned();
        if cursor.rest().starts_with('(') {
            skip_balanced(cursor);
        }
        if is_bean_name(&simple) || is_injection(&[simple.clone()]) {
            annotations.push(simple);
        }
        cursor.skip_gap();
    }
    let start = cursor.position();
    let mut tokens = Vec::new();
    loop {
        cursor.skip_gap();
        if cursor.rest().starts_with('(') {
            break;
        }
        if cursor.rest().starts_with(['{', '}', ';', '=']) || cursor.rest().is_empty() {
            restore(cursor, saved);
            return None;
        }
        tokens.push(read_token(cursor)?);
        if tokens.len() > 16 {
            restore(cursor, saved);
            return None;
        }
    }
    let name = tokens.last()?.clone();
    let return_type = tokens.iter().rev().skip(1).next().cloned().unwrap_or_default();
    let bean = annotations.iter().any(|name| name == "Bean");
    let modifier = |word: &str| tokens.iter().any(|token| token == word);
    let overriding = !modifier("private") && !modifier("static");
    let overridable = overriding && !modifier("final");
    if !is_ident(&name) || name == "if" || name == "for" || name == "while" || name == "switch" || name == "catch" {
        restore(cursor, saved);
        return None;
    }
    let name_range = Range::new(
        shift_back(cursor.position(), &name),
        cursor.position(),
    );
    cursor.skip_gap();
    if !cursor.rest().starts_with('(') {
        restore(cursor, saved);
        return None;
    }
    let params_text = read_balanced(cursor)?;
    let params = count_parameters(&params_text);
    let declared = |cursor: &Cursor| MethodDecl {
        name: name.clone(),
        name_range,
        parameters: params,
        parameter_text: params_text.clone(),
        annotations: annotations.clone(),
        bean,
        return_type: return_type.clone(),
        overriding,
        overridable,
        range: Range::new(start, cursor.position()),
    };
    cursor.skip_gap();
    if cursor.rest().starts_with(';') {
        cursor.bump();
        // 没有返回类型又没有方法体的不是方法声明，比如带参数的枚举常量。
        if tokens.len() < 2 {
            restore(cursor, saved);
            return None;
        }
        return Some(declared(cursor));
    }
    // `throws` 子句读到方法体或分号为止，没有方法体的声明到分号结束。
    if cursor.rest().starts_with("throws") {
        while !cursor.rest().is_empty() && !cursor.rest().starts_with(['{', ';']) {
            cursor.bump();
        }
        if cursor.rest().starts_with(';') {
            cursor.bump();
            return Some(declared(cursor));
        }
    }
    if !cursor.rest().starts_with('{') {
        while !cursor.rest().is_empty() && !cursor.rest().starts_with('{') && !cursor.rest().starts_with(';') {
            cursor.bump();
        }
    }
    if cursor.rest().starts_with('{') {
        cursor.bump();
        let mut depth = 1u32;
        while depth > 0 && !cursor.rest().is_empty() {
            cursor.skip_gap();
            if cursor.rest().starts_with('{') {
                cursor.bump();
                depth += 1;
            } else if cursor.rest().starts_with('}') {
                cursor.bump();
                depth -= 1;
            } else if !scan_call(cursor, calls) {
                cursor.bump();
            }
        }
        return Some(declared(cursor));
    }
    restore(cursor, saved);
    None
}

fn scan_call(cursor: &mut Cursor, calls: &mut Vec<Call>) -> bool {
    let saved = snapshot(cursor);
    let mut parts = Vec::new();
    loop {
        cursor.skip_gap();
        if !cursor.rest().starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
            break;
        }
        let word = read_ident(cursor);
        parts.push(word);
        cursor.skip_gap();
        if cursor.rest().starts_with('.') {
            cursor.bump();
            continue;
        }
        break;
    }
    cursor.skip_gap();
    if parts.len() < 2 || !cursor.rest().starts_with('(') {
        restore(cursor, saved);
        return false;
    }
    let name = parts.pop().unwrap();
    let receiver = parts.join(".");
    let name_range = Range::new(shift_back(cursor.position(), &name), cursor.position());
    let Some(params_text) = read_balanced(cursor) else {
        restore(cursor, saved);
        return false;
    };
    let parameters = count_parameters(&params_text);
    calls.push(Call { name, name_range, parameters, receiver });
    true
}

fn call_being_typed(text: &str, at: Position) -> Option<Call> {
    let byte = openidea_plugin::text::offset(text, at)?;
    let before = &text[..byte];
    let part = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == ' ';
    let start = before.rfind(|c: char| !part(c))?;
    let fragment = before[start..].trim_start_matches(|c: char| !part(c)).trim();
    let (receiver, name) = fragment.rsplit_once('.')?;
    let receiver = receiver.trim();
    if receiver.is_empty() || !is_ident(name) {
        return None;
    }
    let name_start = before.len() - name.len();
    Some(Call {
        name: name.to_owned(),
        name_range: Range::new(openidea_plugin::text::position(text, name_start), at),
        parameters: 0,
        receiver: receiver.trim_end_matches('.').to_owned(),
    })
}

fn type_header(header: &str) -> Option<(TypeKind, usize, Vec<String>)> {
    let (keyword, kind) = if let Some(at) = find_word(header, "class") {
        (at, TypeKind::Class)
    } else if let Some(at) = find_word(header, "interface") {
        (at, TypeKind::Interface)
    } else if let Some(at) = find_word(header, "record") {
        (at, TypeKind::Class)
    } else if let Some(at) = find_word(header, "enum") {
        (at, TypeKind::Class)
    } else {
        return None;
    };
    let after = header[keyword + keyword_len(header, keyword)..].trim_start();
    let name = after.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next()?;
    if name.is_empty() {
        return None;
    }
    let name_at = header.find(name)?;
    let parents = parents_of(&header[keyword..]);
    Some((kind, name_at, parents))
}

fn keyword_len(header: &str, at: usize) -> usize {
    header[at..].split_whitespace().next().unwrap_or("").len()
}

fn name_from_header(header: &str) -> Option<String> {
    let (_, at, _) = type_header(header)?;
    let name = header[at..].split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next()?;
    Some(name.to_owned())
}

/// `after_keyword` 从 `class`、`interface` 或 `record` 这个词开始。
fn parents_of(after_keyword: &str) -> Vec<String> {
    let mut parents = Vec::new();
    // 泛型参数不是父类：`class Child<T extends Runnable> extends Base<Tasks>` 的父类只有 `Base`。
    let text = without_type_arguments(after_keyword);
    for keyword in ["extends", "implements"] {
        let Some(at) = find_word(&text, keyword) else { continue };
        let mut rest = &text[at + keyword.len()..];
        if keyword == "extends" {
            if let Some(cut) = find_word(rest, "implements") {
                rest = &rest[..cut];
            }
        }
        for part in rest.split(',') {
            let name = part.split_whitespace().next().unwrap_or("");
            if is_ident(name) {
                parents.push(name.to_owned());
            }
        }
    }
    parents
}

/// 去掉泛型参数：`Base<Tasks, Long>` 变成 `Base`。
fn without_type_arguments(text: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for ch in text.chars() {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

fn find_word(text: &str, word: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + word.len() <= text.len() {
        if text.is_char_boundary(i) && text[i..].starts_with(word) {
            let before = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let end = i + word.len();
            let after = end == text.len() || text.is_char_boundary(end) && !bytes[end].is_ascii_alphanumeric();
            if before && after {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn read_until_brace(cursor: &mut Cursor) -> Option<String> {
    let start = cursor.byte;
    while !cursor.rest().is_empty() && !cursor.rest().starts_with('{') {
        cursor.bump();
    }
    if !cursor.rest().starts_with('{') {
        return None;
    }
    let header = cursor.text[start..cursor.byte].to_owned();
    cursor.bump();
    Some(header)
}

fn count_parameters(text: &str) -> usize {
    let inner = text.trim().trim_start_matches('(').trim_end_matches(')').trim();
    if inner.is_empty() {
        return 0;
    }
    let mut count = 1;
    let mut depth = 0i32;
    for ch in inner.chars() {
        match ch {
            '(' | '<' => depth += 1,
            ')' | '>' if depth > 0 => depth -= 1,
            ',' if depth == 0 => count += 1,
            _ => {}
        }
    }
    count
}

fn read_balanced(cursor: &mut Cursor) -> Option<String> {
    if !cursor.rest().starts_with('(') {
        return None;
    }
    let start = cursor.byte;
    let mut depth = 0i32;
    while let Some(ch) = cursor.bump() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(cursor.text[start..cursor.byte].to_owned());
                }
            }
            _ => {}
        }
    }
    None
}

fn parameter_type(parameter_text: &str, name: &str) -> Option<String> {
    let inner = parameter_text.trim().trim_start_matches('(').trim_end_matches(')');
    for part in split_args(inner) {
        let mut words = part.split_whitespace().filter(|word| !word.starts_with('@'));
        let kind = words.next()?;
        let ident = words.next().unwrap_or("");
        if ident == name || ident.starts_with(name) && ident[name.len()..].starts_with(|c: char| !c.is_ascii_alphanumeric()) {
            return Some(kind.trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '.').to_owned());
        }
    }
    None
}

fn field_type(model: &FileModel, name: &str) -> Option<String> {
    model.types.iter().flat_map(|ty| ty.fields.iter()).find(|field| field.name == name).map(|field| field.type_name.clone())
}

fn split_args(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut depth = 0i32;
    for ch in text.chars() {
        match ch {
            '(' | '<' => {
                depth += 1;
                current.push(ch);
            }
            ')' | '>' => {
                depth -= 1;
                current.push(ch);
            }
            ',' if depth == 0 => {
                out.push(current.trim().to_owned());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        out.push(current.trim().to_owned());
    }
    out
}

fn read_dotted(cursor: &mut Cursor) -> String {
    let mut out = String::new();
    loop {
        cursor.skip_gap();
        if cursor.rest().starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
            out.push_str(&read_ident(cursor));
            cursor.skip_gap();
            if cursor.rest().starts_with('.') {
                out.push('.');
                cursor.bump();
                continue;
            }
        }
        break;
    }
    out.trim_end_matches('.').to_owned()
}

fn read_ident(cursor: &mut Cursor) -> String {
    let mut out = String::new();
    while cursor.rest().starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
        out.push(cursor.bump().unwrap());
    }
    out
}

fn read_token(cursor: &mut Cursor) -> Option<String> {
    cursor.skip_gap();
    if cursor.rest().starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
        return Some(read_ident(cursor));
    }
    None
}

fn skip_word(cursor: &mut Cursor, word: &str) {
    cursor.skip_gap();
    if cursor.rest().starts_with(word) {
        for _ in word.chars() {
            cursor.bump();
        }
    }
}

fn skip_balanced(cursor: &mut Cursor) {
    if !cursor.rest().starts_with('(') {
        return;
    }
    let mut depth = 0i32;
    while let Some(ch) = cursor.bump() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 { break; }
            }
            _ => {}
        }
    }
}

fn word_range(cursor: &mut Cursor) -> Range {
    let start = cursor.position();
    read_ident(cursor);
    Range::new(start, cursor.position())
}

fn shift_back(at: Position, word: &str) -> Position {
    Position::new(at.line, at.character.saturating_sub(word.encode_utf16().count() as u32))
}

fn is_ident(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => chars.all(|c| c.is_ascii_alphanumeric() || c == '_'),
        _ => false,
    }
}

struct Snap {
    byte: usize,
    line: u32,
    character: u32,
}

fn snapshot(cursor: &Cursor) -> Snap {
    Snap { byte: cursor.byte, line: cursor.line, character: cursor.character }
}

fn restore(cursor: &mut Cursor, snap: Snap) {
    cursor.byte = snap.byte;
    cursor.line = snap.line;
    cursor.character = snap.character;
}

fn header_name_byte(_text: &str, header_start: usize, header: &str) -> Option<usize> {
    let (_, name_at, _) = type_header(header)?;
    Some(header_start + name_at)
}

fn cursor_at(text: &str, byte: usize) -> Cursor<'_> {
    let mut cursor = Cursor::new(text);
    let prefix = &text[..byte];
    cursor.line = prefix.matches('\n').count() as u32;
    let line_start = prefix.rfind('\n').map_or(0, |i| i + 1);
    cursor.character = text[line_start..byte].encode_utf16().count() as u32;
    cursor.byte = byte;
    cursor
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;
    use openidea_plugin::{Location, SymbolInfo};

    fn range_text(text: &str, range: Range) -> String {
        let start = openidea_plugin::text::offset(text, range.start).unwrap();
        let end = openidea_plugin::text::offset(text, range.end).unwrap();
        text[start..end].to_owned()
    }

    /// 一个文件及其索引结果：路径、正文和 edges。
    fn index(path: &str, text: &str) -> (String, String, Edges) {
        let edges = Hierarchy.index(&IndexDocument { path: path.into(), text: text.into(), symbols: Vec::new() });
        (path.to_owned(), text.to_owned(), edges)
    }

    /// 按宿主的规则解析 `path` 文件里覆盖 `word` 的第一个 anchor：先找同 key 的定义，找不到时把
    /// `前缀#` 换成别名目标再找，并去掉落在 anchor 自身位置上的目标。返回每个目标所在的 `文件:行:列`。
    fn targets(files: &[(String, String, Edges)], path: &str, word: &str, anchors: fn(&Edges) -> &[Anchor]) -> Vec<String> {
        let key = key_of(files, path, word, anchors);
        let own = {
            let (_, _, edges) = files.iter().find(|(file, _, _)| file == path).unwrap();
            anchors(edges).iter().find(|anchor| anchor.key == key).map(|anchor| anchor.range)
        };
        let mut keys = vec![key];
        let mut seen: Vec<String> = Vec::new();
        let mut found = Vec::new();
        while let Some(key) = keys.pop() {
            // 宿主一次解析最多处理 64 个 key，每个前缀最多展开 64 条别名。
            if seen.len() >= 64 || seen.contains(&key) {
                continue;
            }
            seen.push(key.clone());
            let mut defined = false;
            for (file, _, edges) in files {
                for anchor in edges.definitions.iter().filter(|anchor| anchor.key == key) {
                    defined = true;
                    if *file == path && own == Some(anchor.range) {
                        continue;
                    }
                    found.push(format!("{file}:{}:{}", anchor.range.start.line, anchor.range.start.character));
                }
            }
            if defined {
                continue;
            }
            if let Some((prefix, member)) = key.split_once('#') {
                let from = format!("{prefix}#");
                let expanded: Vec<String> = files
                    .iter()
                    .flat_map(|(_, _, edges)| edges.aliases.iter())
                    .filter(|alias| alias.prefix == from)
                    .take(64)
                    .map(|alias| format!("{}{member}", alias.target))
                    .collect();
                keys.extend(expanded);
            }
        }
        found.sort();
        found
    }

    /// `word` 在 `text` 里第一次出现的位置，格式与 [`targets`] 一致。
    fn where_is(path: &str, text: &str, word: &str) -> String {
        let at = text.find(word).unwrap();
        let before = &text[..at];
        let line = before.matches('\n').count();
        let column = before.rsplit('\n').next().unwrap().encode_utf16().count();
        format!("{path}:{line}:{column}")
    }

    /// `path` 文件里覆盖 `word` 的第一个 anchor 的 key，`anchors` 选中定义、引用或 marker。
    fn key_of(files: &[(String, String, Edges)], path: &str, word: &str, anchors: fn(&Edges) -> &[Anchor]) -> String {
        let (_, text, edges) = files.iter().find(|(file, _, _)| file == path).unwrap();
        let anchor = anchors(edges).iter().find(|anchor| range_text(text, anchor.range) == word).unwrap();
        anchor.key.clone()
    }

    #[test]
    fn parses_parents_methods_and_calls() {
        let text = r#"
            package com.acme;
            import com.other.Base;
            class Child extends Base implements Runnable {
                void run() {
                    service.save(user);
                }
                String name() { return ""; }
            }
        "#;
        let model = parse_java(text);
        assert_eq!(model.package, "com.acme");
        assert_eq!(model.types[0].name, "Child");
        assert_eq!(model.types[0].parents, vec!["Base".to_owned(), "Runnable".to_owned()]);
        assert_eq!(model.types[0].methods.len(), 2);
        assert_eq!(model.calls.len(), 1);
        assert_eq!(model.calls[0].receiver, "service");
        assert_eq!(model.calls[0].name, "save");
        assert_eq!(model.calls[0].parameters, 1);
        assert_eq!(range_text(text, model.types[0].methods[0].name_range), "run");
    }

    #[test]
    fn arrows_and_call_sites_resolve_through_the_index() {
        let base = "package a;\ninterface Base {\n  void run();\n}\n";
        let child = "package a;\nclass Child implements Base {\n  public void run() {}\n}\n";
        let demo = "package a;\nclass Demo {\n  void go(Base base) { base.run(); }\n}\n";
        let files = [index("Base.java", base), index("Child.java", child), index("Demo.java", demo)];

        let up = key_of(&files, "Child.java", "run", |edges| &edges.markers);
        assert!(up.starts_with("super."), "{up}");
        assert_eq!(targets(&files, "Child.java", "run", |edges| &edges.markers), [where_is("Base.java", base, "run")]);

        let down = key_of(&files, "Base.java", "run", |edges| &edges.markers);
        assert!(down.starts_with("all."), "{down}");
        assert_eq!(targets(&files, "Base.java", "run", |edges| &edges.markers), [where_is("Child.java", child, "run")]);

        assert_eq!(targets(&files, "Demo.java", "run", |edges| &edges.references), [where_is("Base.java", base, "run")]);
    }

    #[test]
    fn every_implementation_is_a_target_of_the_down_arrow() {
        let base = "package a;\ninterface Base {\n  void run();\n}\n";
        let one = "package a;\nclass One implements Base {\n  public void run() {}\n}\n";
        let two = "package a;\nclass Two implements Base {\n  public void run() {}\n}\n";
        let files = [index("Base.java", base), index("One.java", one), index("Two.java", two)];
        assert_eq!(
            targets(&files, "Base.java", "run", |edges| &edges.markers),
            [where_is("One.java", one, "run"), where_is("Two.java", two, "run")]
        );
    }

    #[test]
    fn an_indirect_implementation_is_a_target_of_the_down_arrow() {
        let root = "package a;\nabstract class Root {\n  abstract void run();\n}\n";
        let base = "package a;\nabstract class Base extends Root {\n}\n";
        let child = "package a;\nclass Child extends Base {\n  public void run() {}\n}\n";
        let files = [index("Root.java", root), index("Base.java", base), index("Child.java", child)];
        assert_eq!(targets(&files, "Root.java", "run", |edges| &edges.markers), [where_is("Child.java", child, "run")]);
    }

    #[test]
    fn forty_implementations_are_all_listed() {
        let base = "package a;\ninterface Base {\n  void run();\n}\n";
        let implementations: Vec<(String, String)> = (0..40)
            .map(|n| (format!("Impl{n}.java"), format!("package a;\nclass Impl{n} implements Base {{\n  public void run() {{}}\n}}\n")))
            .collect();
        let mut files = vec![index("Base.java", base)];
        let mut expected = Vec::new();
        for (path, text) in &implementations {
            files.push(index(path, text));
            expected.push(where_is(path, text, "run"));
        }
        expected.sort();
        assert_eq!(targets(&files, "Base.java", "run", |edges| &edges.markers), expected);
    }

    #[test]
    fn a_method_the_parent_does_not_declare_has_no_up_arrow() {
        let base = "package a;\ninterface Base {\n  void run();\n}\n";
        let child = "package a;\nclass Child implements Base {\n  public void run() {}\n  public void close() {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        let up = key_of(&files, "Child.java", "close", |edges| &edges.markers);
        assert!(up.starts_with("super."), "{up}");
        assert!(targets(&files, "Child.java", "close", |edges| &edges.markers).is_empty());
    }

    #[test]
    fn a_same_named_class_in_another_package_is_not_a_target() {
        let other = "package b;\nclass Base {\n  void run() {}\n}\n";
        let child = "package a;\nimport b.Base;\nclass Child extends Base {\n  public void run() {}\n}\n";
        let files = [
            index("a/Base.java", "package a;\nclass Base {\n  void run() {}\n}\n"),
            index("b/Base.java", other),
            index("a/Child.java", child),
        ];
        assert_eq!(targets(&files, "a/Child.java", "run", |edges| &edges.markers), [where_is("b/Base.java", other, "run")]);
    }

    #[test]
    fn bean_marker_reaches_every_definition() {
        let service = "package a;\n@Service\nclass UserService {\n}\n";
        let config = "package a;\nclass Config {\n  @Bean\n  UserService users() { return null; }\n}\n";
        let demo = "package a;\nclass Demo {\n  @Autowired\n  UserService users;\n}\n";
        let files = [index("UserService.java", service), index("Config.java", config), index("Demo.java", demo)];
        let expected = [where_is("Config.java", config, "users"), where_is("UserService.java", service, "UserService")];
        assert_eq!(targets(&files, "Demo.java", "users", |edges| &edges.markers), expected);
    }

    #[test]
    fn a_same_named_class_in_another_package_is_not_the_bean_target() {
        let service = "package a;\n@Service\nclass UserService {\n}\n";
        let plain = "package b;\nclass UserService {\n}\n";
        let demo = "package b;\nclass Demo {\n  @Autowired\n  UserService users;\n}\n";
        let files = [index("a/UserService.java", service), index("b/UserService.java", plain), index("b/Demo.java", demo)];
        assert_eq!(targets(&files, "b/Demo.java", "users", |edges| &edges.markers), [where_is("b/UserService.java", plain, "UserService")]);
    }

    #[test]
    fn bean_targets_do_not_tie_a_field_name_to_other_names() {
        // 注入字段只发布 marker，落在别的声明上的 Bean 目标范围是空的。
        // 这两类 anchor 都不会成为重命名的范围，改字段名不会连带改类名，反之也不会。
        let api = "package a;\ninterface UserService {\n}\n";
        let impl_ = "package a;\n@Service\nclass UserServiceImpl implements UserService {\n}\n";
        let config = "package a;\nclass Config {\n  @Bean\n  UserService users() { return null; }\n}\n";
        let demo = "package a;\nclass Demo {\n  @Autowired\n  UserService users;\n}\n";
        let files = [index("UserService.java", api), index("UserServiceImpl.java", impl_), index("Config.java", config), index("Demo.java", demo)];
        assert!(files[3].2.references.is_empty());
        for (_, _, edges) in &files {
            for anchor in edges.definitions.iter().filter(|anchor| anchor.key.starts_with("bean.")) {
                // 唯一的例外是带注解的类自己的定义：它落在自己的名字上，key 也只属于它自己。
                if anchor.key == "bean.a.UserServiceImpl#bean" {
                    assert_ne!(anchor.range.start, anchor.range.end);
                    continue;
                }
                assert_eq!(anchor.range.start, anchor.range.end, "{}", anchor.key);
            }
            for anchor in edges.definitions.iter().filter(|anchor| anchor.key.starts_with("type.")) {
                assert_ne!(anchor.range.start, anchor.range.end, "{}", anchor.key);
            }
        }
        assert_eq!(targets(&files, "Demo.java", "users", |edges| &edges.markers).len(), 2);
    }

    #[test]
    fn an_interface_typed_field_points_to_its_implementation() {
        let api = "package a;\ninterface UserService {\n}\n";
        let impl_ = "package a;\n@Service\nclass UserServiceImpl implements UserService {\n}\n";
        let demo = "package a;\nclass Demo {\n  @Autowired\n  UserService users;\n}\n";
        let files = [index("UserService.java", api), index("UserServiceImpl.java", impl_), index("Demo.java", demo)];
        assert_eq!(targets(&files, "Demo.java", "users", |edges| &edges.markers), [where_is("UserServiceImpl.java", impl_, "UserServiceImpl")]);
    }

    #[test]
    fn an_implementation_behind_an_abstract_class_is_still_found() {
        let api = "package a;\ninterface UserService {\n}\n";
        let base = "package a;\nabstract class BaseUserService implements UserService {\n}\n";
        let impl_ = "package a;\n@Service\nclass UserServiceImpl extends BaseUserService {\n}\n";
        let demo = "package a;\nclass Demo {\n  @Autowired\n  UserService users;\n}\n";
        let files = [index("UserService.java", api), index("BaseUserService.java", base), index("UserServiceImpl.java", impl_), index("Demo.java", demo)];
        let expected = [where_is("UserService.java", api, "UserService"), where_is("UserServiceImpl.java", impl_, "UserServiceImpl")];
        assert_eq!(targets(&files, "Demo.java", "users", |edges| &edges.markers), expected);
    }

    #[test]
    fn a_declaration_with_a_throws_clause_gets_both_arrows() {
        let api = "package a;\ninterface TasksService {\n  TaskVO query() throws Exception;\n}\n";
        let impl_ = "package a;\nclass TasksServiceImpl implements TasksService {\n  public TaskVO query() throws Exception { return null; }\n}\n";
        let files = [index("TasksService.java", api), index("TasksServiceImpl.java", impl_)];
        assert_eq!(targets(&files, "TasksService.java", "query", |edges| &edges.markers), [where_is("TasksServiceImpl.java", impl_, "query")]);
        let up = key_of(&files, "TasksServiceImpl.java", "query", |edges| &edges.markers);
        assert!(up.starts_with("super."), "{up}");
        assert_eq!(targets(&files, "TasksServiceImpl.java", "query", |edges| &edges.markers), [where_is("TasksService.java", api, "query")]);
    }

    #[test]
    fn enum_methods_are_indexed() {
        let text = "package a;\nenum YesNo {\n    YES(\"1\"),\n    NO(\"0\");\n\n    private String code;\n\n    public String getCode() {\n        return code;\n    }\n}\n";
        let demo = "package a;\nclass Demo {\n  void go(YesNo yesNo) {\n    yesNo.getCode();\n  }\n}\n";
        let files = [index("YesNo.java", text), index("Demo.java", demo)];
        assert_eq!(targets(&files, "Demo.java", "getCode", |edges| &edges.references), [where_is("YesNo.java", text, "getCode")]);
        // 带参数的枚举常量不是方法。
        assert!(!files[0].2.definitions.iter().any(|anchor| anchor.key.contains("#NO/") || anchor.key.contains("#YES/")));
    }

    #[test]
    fn type_arguments_are_not_parents() {
        let text = "package a;\nimport b.Base;\nclass Child<T extends Runnable> extends Base<Tasks, Long> {\n  public void run() {}\n}\n";
        let (_, _, edges) = index("Child.java", text);
        let up: Vec<&str> = edges.markers.iter().filter(|anchor| anchor.key.starts_with("super.")).map(|anchor| anchor.key.as_str()).collect();
        assert_eq!(up, ["super.b.Base#run/0"]);
    }

    #[test]
    fn completion_comes_from_the_symbol_index_without_searching_the_project() {
        let host = MockHost::install();
        let user = "package a;\nclass User {\n  void save(String id) {}\n}\n";
        host.add_file("/project/src/User.java", user);
        host.set_symbols(
            "/project",
            vec![SymbolInfo {
                name: "User".into(),
                kind: "class".into(),
                container: None,
                location: Location { path: "/project/src/User.java".into(), range: Range::default() },
            }],
        );
        host.on_search(|_, _| panic!("补全不能搜索整个项目"));
        let text = "package a;\nclass Demo {\n  void go() { User.sa }\n}\n";
        let at = openidea_plugin::text::position(text, text.find("User.sa").unwrap() + "User.sa".len());
        let doc = Document { path: "/project/src/Demo.java".into(), language: "java".into(), version: 1, text: text.into() };
        let items = Hierarchy.completion(&doc, at, None);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].sort_text.as_deref(), Some("!save"));
        assert!(items[0].label.starts_with("精确 "));
        assert_eq!(items[0].insert_text, "save");
    }

    #[test]
    fn only_calls_with_a_known_receiver_publish_references() {
        let text = "package a;\nimport b.Order;\nclass Demo {\n  @Autowired\n  UserService users;\n  void go(User user) {\n    user.save();\n    users.save();\n    Order.find();\n    logger.info(\"x\");\n  }\n}\n";
        let (_, _, edges) = index("Demo.java", text);
        let keys: Vec<&str> = edges.references.iter().map(|anchor| anchor.key.as_str()).collect();
        assert_eq!(keys, ["a.User#save/0", "a.UserService#save/0", "b.Order#find/0"]);
    }

    #[test]
    fn an_inherited_method_is_found_through_the_parents() {
        let base = "package a;\ninterface Base {\n  void run();\n}\n";
        let child = "package a;\ninterface Child extends Base {\n}\n";
        let demo = "package a;\nclass Demo {\n  void go(Child child) { child.run(); }\n}\n";
        let files = [index("Base.java", base), index("Child.java", child), index("Demo.java", demo)];
        assert_eq!(targets(&files, "Demo.java", "run", |edges| &edges.references), [where_is("Base.java", base, "run")]);
    }

    #[test]
    fn a_receiver_is_typed_by_the_parameters_of_its_own_method() {
        let text = "package a;\nclass Demo {\n  @Autowired\n  UserService user;\n  void save(User user) { user.getId(); }\n  void update(Order order) { user.getId(); }\n}\n";
        let (_, _, edges) = index("Demo.java", text);
        let keys: Vec<&str> = edges.references.iter().map(|anchor| anchor.key.as_str()).collect();
        assert_eq!(keys, ["a.User#getId/0", "a.UserService#getId/0"]);
    }

    #[test]
    fn a_multibyte_character_before_the_receiver_does_not_panic() {
        let text = "class Demo { void go() { 用户.sa } }";
        let at = openidea_plugin::text::position(text, text.find("用户.sa").unwrap() + "用户.sa".len());
        assert!(call_being_typed(text, at).is_none());
    }

    #[test]
    fn methods_that_cannot_be_overridden_have_no_down_arrow() {
        let text = "package a;\nclass Demo extends Base {\n  Demo() {}\n  private void load() {}\n  static void main(String[] args) {}\n  public final void init() {}\n  void run() {}\n}\n";
        let (_, _, edges) = index("Demo.java", text);
        let lines = |prefix: &str| -> Vec<u32> {
            edges.markers.iter().filter(|anchor| anchor.key.starts_with(prefix)).map(|anchor| anchor.range.start.line).collect()
        };
        assert_eq!(lines("all."), [6]);
        assert_eq!(lines("super."), [5, 6]);
    }

    #[test]
    fn a_method_with_a_valued_annotation_is_indexed() {
        let text = "package a;\nclass Demo {\n  @GetMapping(\"/x\")\n  public void handle(Order order) { order.save(); }\n}\n";
        let (_, _, edges) = index("Demo.java", text);
        let declared: Vec<&str> = edges.definitions.iter().map(|anchor| anchor.key.as_str()).filter(|key| key.starts_with("a.Demo#")).collect();
        assert_eq!(declared, ["a.Demo#handle/1"]);
        assert!(edges.references.iter().any(|anchor| anchor.key == "a.Order#save/0"));
    }

    #[test]
    fn an_injected_field_with_an_initializer_anchors_its_name() {
        let text = "package a;\nclass Demo {\n  @Autowired\n  UserService service = factory.build();\n}\n";
        let model = parse_java(text);
        assert_eq!(range_text(text, model.types[0].fields[0].name_range), "service");
    }

    #[test]
    fn chinese_comment_does_not_split_a_character() {
        let text = "package a;\n/** 请求父类 */\nclass Child extends Base {\n  void run() {}\n}\n";
        let model = parse_java(text);
        assert_eq!(model.types[0].name, "Child");
        assert_eq!(model.types[0].parents, vec!["Base".to_owned()]);
    }
}
