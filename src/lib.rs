//! Java 方法的父子类跳转，以及按接收者类型精确跳到同名方法。
//!
//! 跳转关系全部在后台索引里发布，由宿主直接解析，编辑时不再让插件去搜索项目。
//! 每个方法发布两个定义：`全限定类名#方法名(参数类型)` 关联重写关系，参数类型取擦除后的简单名；
//! `全限定类名#方法名/参数个数` 解析调用点。向上箭头、向下箭头和 Spring Bean 图标是带前缀的
//! marker：宿主先找同 key 的定义，找不到时把第一个 `#` 之前的部分按别名改写后再找。
//! 别名的前缀和目标都必须以 `#` 结尾，否则宿主丢弃整个文件的索引。
//! 父类用类型变量声明的参数在 key 里记作 `*`，非泛型子类按父类的类型实参对上它。
//! 补全项使用 `!` 前缀，排在语言服务结果之前。

use openidea_plugin::indexing::{Alias, Anchor, Document as IndexDocument, DocumentIndexer, Edges};
use openidea_plugin::providers::{CompletionItem, CompletionKind, Document, Providers};
use openidea_plugin::{Error, Invocation, Plugin, Position, Project, Range, host, register_plugin};

/// 补全一次最多读取的声明文件数，编辑器回调超过 50ms 的结果会被丢弃。
const MAX_TYPE_FILES: usize = 8;

/// 可以出现在方法声明开头的修饰符。修饰符后面的 `<T>` 是方法自己的类型参数，不属于它。
const MODIFIERS: [&str; 9] =
    ["public", "private", "protected", "static", "final", "abstract", "synchronized", "native", "default"];

#[derive(Default)]
pub struct Hierarchy;

impl Plugin for Hierarchy {
    fn run_command(&mut self, id: &str, _ctx: &Invocation, _arg: Option<&str>) -> Result<Option<String>, Error> {
        Err(format!("unknown command {id}").into())
    }
}

register_plugin!(Hierarchy, providers, indexing);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Parent {
    name: String,
    /// 父类的类型实参（简单名）：`extends Base<String>` 得到 `String`。通配符不记录。
    arguments: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TypeDecl {
    name: String,
    kind: TypeKind,
    /// 类或接口名的范围。
    name_range: Range,
    parents: Vec<Parent>,
    /// 类型自己的类型参数名：`class Base<T, U>` 得到 `T`、`U`。
    type_parameters: Vec<String>,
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
    /// 规范化后的形参类型，重载按这个区分，不只看参数个数。
    parameter_types: String,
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
            let parents: Vec<(String, Vec<String>)> = ty
                .parents
                .iter()
                .filter_map(|parent| Some((resolve_type_name(&model, &parent.name)?, parent.arguments.clone())))
                .collect();
            let parent_names: Vec<&str> = parents.iter().map(|(name, _)| name.as_str()).collect();
            // 父类方法上的向下箭头以 `all.<父类>#成员` 为 key。每个子类为它的父类登记两条别名：
            // 一条指向 `sub.<父类>#成员`，那里的定义是直接重写该方法的方法，一次查找全部列出；
            // 另一条指向 `all.<本类>#成员`，让同一个箭头继续沿子类往下找，间接的实现也能找到。
            for parent in &parent_names {
                edges.aliases.push(alias(&format!("all.{parent}#"), &format!("sub.{parent}#")));
                edges.aliases.push(alias(&format!("all.{parent}#"), &format!("all.{owner}#")));
            }
            // 子类方法上的向上箭头是 `super.<父类>#成员`，经父类自己发布的别名落到父类的方法定义。
            edges.aliases.push(alias(&format!("super.{owner}#"), &format!("{owner}#")));
            // 本类没有声明的方法沿 `<父类>#` 的别名继续向上找，继承来的成员也能找到。
            for parent in &parent_names {
                edges.aliases.push(alias(&format!("{owner}#"), &format!("{parent}#")));
            }
            for method in &ty.methods {
                let key = method_key(&owner, &method.name, &method.parameter_types);
                edges.definitions.push(anchor(&key, method.name_range));
                edges.definitions.push(anchor(&call_key(&owner, &method.name, method.parameters), method.name_range));
                if method.overridable {
                    edges.markers.push(anchor(&format!("all.{key}"), method.name_range));
                    // 参数落在类型变量上的方法再发布一个通配的 key，子类里对应的参数是具体类型。
                    if let Some(wildcard) = wildcard_member(&method.name, &method.parameter_types, &ty.type_parameters) {
                        edges.definitions.push(anchor(&format!("{owner}#{wildcard}"), method.name_range));
                        edges.markers.push(anchor(&format!("all.{owner}#{wildcard}"), method.name_range));
                    }
                }
                if method.overriding {
                    for (parent, arguments) in &parents {
                        let parent_key = method_key(parent, &method.name, &method.parameter_types);
                        edges.references.push(anchor(&parent_key, method.name_range));
                        edges.markers.push(anchor(&format!("super.{parent_key}"), method.name_range));
                        edges.definitions.push(anchor(&format!("sub.{parent_key}"), method.name_range));
                        // 非泛型子类按父类的类型实参再发布一份通配的 key，对上父类里类型变量位置的参数。
                        // 泛型子类只按类型变量的名字匹配，否则两个 key 都能解析，会出现两个箭头。
                        let wildcard = ty
                            .type_parameters
                            .is_empty()
                            .then(|| wildcard_member(&method.name, &method.parameter_types, arguments))
                            .flatten();
                        if let Some(wildcard) = wildcard {
                            let parent_key = format!("{parent}#{wildcard}");
                            edges.references.push(anchor(&parent_key, method.name_range));
                            edges.markers.push(anchor(&format!("super.{parent_key}"), method.name_range));
                            edges.definitions.push(anchor(&format!("sub.{parent_key}"), method.name_range));
                        }
                    }
                }
                if method.bean && !method.return_type.is_empty() {
                    if let Some(qualified) = resolve_type_name(&model, &without_type_arguments(&method.return_type)) {
                        edges.definitions.push(position(&format!("bean.{qualified}#bean"), method.name_range.start));
                    }
                }
            }
            // 注入字段的图标以 `bean.<类型>#bean` 为 key：先找这个类型的 Bean，找不到时经别名落到
            // `type.<类型>#bean` 的声明上，再沿子类继续找，间接实现的 Bean 也能找到。
            edges.definitions.push(anchor(&format!("type.{owner}#bean"), ty.name_range));
            edges.aliases.push(alias(&format!("bean.{owner}#"), &format!("type.{owner}#")));
            for parent in &parent_names {
                edges.aliases.push(alias(&format!("bean.{parent}#"), &format!("bean.{owner}#")));
            }
            if is_bean(&ty.annotations) {
                // 带注解的类是它自身类型的 Bean，也是它父类类型的 Bean。
                edges.definitions.push(anchor(&format!("bean.{owner}#bean"), ty.name_range));
                for parent in &parent_names {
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
            edges.references.push(anchor(&call_key(&owner, &call.name, call.parameters), call.name_range));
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
        // 读完整个类型，泛型字段才不会半路丢弃；读不了就退回原处。
        let Some((token, token_end)) = read_type_token(cursor) else {
            restore(cursor, saved);
            return None;
        };
        if is_injection(&[token.clone()]) || is_bean_name(&token) {
            annotations.push(token);
        } else {
            tokens.push(token);
            name_end = token_end;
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
    // 泛型实参不参与类型解析，`List<User>` 的类型就是 `List`。
    let type_name = without_type_arguments(&tokens.pop()?);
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

/// `全限定类名#方法名(参数类型)`，继承链上同一个签名的方法共用这个 key。
fn method_key(owner: &str, name: &str, parameter_types: &str) -> String {
    format!("{owner}#{name}{parameter_types}")
}

/// `全限定类名#方法名/参数个数`，调用点只知道参数个数。
fn call_key(owner: &str, name: &str, parameters: usize) -> String {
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
    let (kind, _) = type_header(&header)?;
    let type_name = name_from_header(&header)?;
    let after_keyword = after_type_keyword(&header)?;
    let parents = parent_specs(after_keyword);
    let type_parameters = type_parameters_of(after_keyword);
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
    Some(TypeDecl { name: type_name, kind, name_range, parents, type_parameters, methods, annotations, fields })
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
        let Some((token, _)) = read_type_token(cursor) else {
            restore(cursor, saved);
            return None;
        };
        tokens.push(token);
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
    let parameter_types = parameter_signature(&params_text);
    let declared = |cursor: &Cursor| MethodDecl {
        name: name.clone(),
        name_range,
        parameters: params,
        parameter_text: params_text.clone(),
        parameter_types: parameter_types.clone(),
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

/// 类型声明头里从 `class`、`interface`、`record` 或 `enum` 这个词开始的部分。
fn after_type_keyword(header: &str) -> Option<&str> {
    let at = ["class", "interface", "record", "enum"].into_iter().find_map(|word| find_word(header, word))?;
    Some(&header[at..])
}

fn type_header(header: &str) -> Option<(TypeKind, usize)> {
    let after_keyword = after_type_keyword(header)?;
    let keyword = after_keyword.split_whitespace().next().unwrap_or("");
    let kind = if keyword == "interface" { TypeKind::Interface } else { TypeKind::Class };
    let after = after_keyword[keyword.len()..].trim_start();
    let name = after.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next()?;
    if name.is_empty() {
        return None;
    }
    let name_at = header.find(name)?;
    Some((kind, name_at))
}

fn name_from_header(header: &str) -> Option<String> {
    let (_, at) = type_header(header)?;
    let name = header[at..].split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next()?;
    Some(name.to_owned())
}

/// 类型声明头里的父类及其类型实参。`extends`、`implements` 只在泛型参数之外才算关键字，
/// 所以 `class Child<T extends Runnable> extends Base<Tasks>` 的父类只有 `Base`。
fn parent_specs(after_keyword: &str) -> Vec<Parent> {
    let mut specs = Vec::new();
    let mut clause = String::new();
    let mut in_clause = false;
    let mut depth = 0usize;
    let mut rest = after_keyword;
    while let Some(ch) = rest.chars().next() {
        if ch == '<' {
            depth += 1;
        } else if ch == '>' {
            depth = depth.saturating_sub(1);
        }
        if depth == 0 && (ch.is_ascii_alphabetic() || ch == '_') {
            let word: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
            rest = &rest[word.len()..];
            if word == "extends" || word == "implements" {
                specs.extend(parent_clause(&clause));
                clause.clear();
                in_clause = true;
            } else if in_clause {
                clause.push_str(&word);
            }
            continue;
        }
        if in_clause {
            clause.push(ch);
        }
        rest = &rest[ch.len_utf8()..];
    }
    specs.extend(parent_clause(&clause));
    specs
}

/// `extends Base<Tasks>` 或 `implements A<String>, B` 里逗号分开的每一个父类。
fn parent_clause(clause: &str) -> Vec<Parent> {
    split_args(clause)
        .iter()
        .filter_map(|part| {
            let (head, arguments) = match part.split_once('<') {
                Some((head, _)) => (head, type_argument_names(&part[head.len()..])),
                None => (part.as_str(), Vec::new()),
            };
            let name = head.trim();
            // 带包名的父类保持全名，resolve_type_name 会直接使用它。
            is_ident(name.rsplit('.').next()?).then(|| Parent { name: name.to_owned(), arguments })
        })
        .collect()
}

/// `<String, List<Integer>>` 里每个类型实参的简单名。通配符没有标识符，自然被跳过。
fn type_argument_names(arguments: &str) -> Vec<String> {
    let Some(inner) = arguments.strip_prefix('<').and_then(angle_inner) else { return Vec::new() };
    split_args(inner).iter().filter_map(|argument| leading_identifier(argument)).map(|name| simple_name(name).to_owned()).collect()
}

/// 类型声明的类型参数名：`class Base<T, U extends Comparable<U>>` 得到 `T`、`U`。
fn type_parameters_of(after_keyword: &str) -> Vec<String> {
    let Some(arguments) = after_type_name(after_keyword).strip_prefix('<') else { return Vec::new() };
    let Some(inner) = angle_inner(arguments) else { return Vec::new() };
    split_args(inner).iter().filter_map(|parameter| leading_identifier(parameter)).map(str::to_owned).collect()
}

/// `after_keyword` 里类型名之后的部分。
fn after_type_name(after_keyword: &str) -> &str {
    let keyword_len = after_keyword.split_whitespace().next().map_or(0, |word| word.len());
    let after_name = after_keyword[keyword_len..].trim_start();
    let name_len = leading_identifier(after_name).map_or(0, |name| name.len());
    after_name[name_len..].trim_start()
}

/// `rest` 从 `<` 之后开始，返回到与之配对的 `>` 为止的内容。
fn angle_inner(rest: &str) -> Option<&str> {
    let mut depth = 1usize;
    for (at, ch) in rest.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&rest[..at]);
                }
            }
            _ => {}
        }
    }
    None
}

/// `text` 开头的标识符，可以带包名。
fn leading_identifier(text: &str) -> Option<&str> {
    let len = text.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '.').map(char::len_utf8).sum();
    (len > 0).then(|| &text[..len])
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

/// 读一个带类型实参和数组后缀的类型，连同标识符结束的位置一起返回。
fn read_type_token(cursor: &mut Cursor) -> Option<(String, Position)> {
    cursor.skip_gap();
    if !cursor.rest().starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        return None;
    }
    let mut token = read_ident(cursor);
    let end = cursor.position();
    cursor.skip_gap();
    if cursor.rest().starts_with('<') {
        let arguments = read_type_arguments(cursor)?;
        // 修饰符后面的 `<T>` 是方法自己的类型参数，不属于修饰符。
        if !MODIFIERS.contains(&token.as_str()) {
            token.push_str(&arguments);
        }
    }
    cursor.skip_gap();
    while cursor.rest().starts_with('[') {
        token.push_str("[]");
        cursor.bump();
        cursor.skip_gap();
        if cursor.rest().starts_with(']') {
            cursor.bump();
            cursor.skip_gap();
        }
    }
    Some((token, end))
}

fn read_type_arguments(cursor: &mut Cursor) -> Option<String> {
    if !cursor.rest().starts_with('<') {
        return None;
    }
    let start = cursor.byte;
    let mut depth = 0i32;
    while let Some(ch) = cursor.bump() {
        match ch {
            '<' => depth += 1,
            '>' => {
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

/// 形参的擦除类型，形如 `(String,int[])`。去掉注解、注释和参数名，可变参数按数组算，
/// 泛型实参去掉。重载按这个区分，不只看参数个数。
fn parameter_signature(parameter_text: &str) -> String {
    let plain = without_comments(&without_annotations(&parameter_text.replace("...", "[]")));
    let inner = plain.trim().trim_start_matches('(').trim_end_matches(')');
    let types: Vec<String> = split_args(inner).iter().map(|part| parameter_kind(part)).collect();
    format!("({})", types.join(","))
}

/// `plain` 是去掉注解和注释以后的一个参数：`String name`，或者只有类型的 `String`。
fn parameter_kind(plain: &str) -> String {
    let words: Vec<&str> = plain.split_whitespace().filter(|word| *word != "final").collect();
    match words.len() {
        0 => String::new(),
        1 => simple_type(words[0]),
        // 最后一个词是参数名。C 风格的数组写在名字后面：`String args[]` 的类型是 `String[]`。
        _ => {
            simple_type(&words[..words.len() - 1].join(""))
                + words[words.len() - 1].trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_')
        }
    }
}

/// 擦除后的简单类型名：`java.util.List<String>` 变成 `List`，`String[]` 保持不变。
fn simple_type(raw: &str) -> String {
    simple_name(&without_type_arguments(raw)).to_owned()
}

/// 去掉注解。注解的参数可能带括号和空格，不能进入签名。
fn without_annotations(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut at = 0;
    while at < chars.len() {
        if chars[at] != '@' {
            out.push(chars[at]);
            at += 1;
            continue;
        }
        at += 1;
        while at < chars.len() && chars[at].is_whitespace() {
            at += 1;
        }
        while at < chars.len() && (chars[at].is_ascii_alphanumeric() || chars[at] == '_' || chars[at] == '.') {
            at += 1;
        }
        while at < chars.len() && chars[at].is_whitespace() {
            at += 1;
        }
        if at < chars.len() && chars[at] == '(' {
            let mut depth = 0usize;
            while at < chars.len() {
                match chars[at] {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            at += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                at += 1;
            }
        }
    }
    out
}

/// 去掉 `//` 和 `/* */` 注释，注释里的逗号会把参数拆错。
fn without_comments(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        if rest.starts_with("//") {
            rest = rest.split_once('\n').map_or("", |(_, after)| after);
        } else if rest.starts_with("/*") {
            rest = rest[2..].split_once("*/").map_or("", |(_, after)| after);
        } else {
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

/// 把类型是 `variables` 里之一的参数换成 `*`，数组后缀保留。声明类型自己的类型参数和父类的
/// 类型实参都可能出现在这里。没有参数落在这些位置上时返回 `None`。
fn wildcard_member(name: &str, parameter_types: &str, variables: &[String]) -> Option<String> {
    let mut changed = false;
    let types: Vec<String> = parameter_types
        .trim_matches(['(', ')'])
        .split(',')
        .filter(|kind| !kind.is_empty())
        .map(|kind| {
            let base = kind.trim_end_matches("[]");
            if variables.iter().any(|variable| variable == base) {
                changed = true;
                format!("*{}", &kind[base.len()..])
            } else {
                kind.to_owned()
            }
        })
        .collect();
    changed.then(|| format!("{name}({})", types.join(",")))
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
    let (_, name_at) = type_header(header)?;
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

    /// `path` 文件里覆盖 `word` 的 anchor 的 key，`anchors` 选中定义、引用或 marker。
    fn keys_at(files: &[(String, String, Edges)], path: &str, word: &str, anchors: fn(&Edges) -> &[Anchor]) -> Vec<String> {
        let (_, text, edges) = files.iter().find(|(file, _, _)| file == path).unwrap();
        anchors(edges).iter().filter(|anchor| range_text(text, anchor.range) == word).map(|anchor| anchor.key.clone()).collect()
    }

    /// 按宿主的规则解析 `key`：先找同 key 的定义，找不到时把第一个 `#` 之前的部分按别名改写后再找，
    /// 并去掉落在 anchor 自身位置上的目标。返回每个目标所在的 `文件:行:列`。
    fn targets(files: &[(String, String, Edges)], path: &str, key: &str) -> Vec<String> {
        let own = {
            let (_, _, edges) = files.iter().find(|(file, _, _)| file == path).unwrap();
            edges
                .definitions
                .iter()
                .chain(&edges.references)
                .chain(&edges.markers)
                .find(|anchor| anchor.key == key)
                .map(|anchor| anchor.range)
        };
        let mut keys = vec![key.to_owned()];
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

    /// `path` 文件里覆盖 `word` 的第一个 marker 的解析结果。
    fn marker_targets(files: &[(String, String, Edges)], path: &str, word: &str) -> Vec<String> {
        let keys = keys_at(files, path, word, |edges| &edges.markers);
        assert!(!keys.is_empty(), "no marker covers {word} in {path}");
        targets(files, path, &keys[0])
    }

    /// `path` 文件里覆盖 `word` 的第一个引用的解析结果。
    fn reference_targets(files: &[(String, String, Edges)], path: &str, word: &str) -> Vec<String> {
        let keys = keys_at(files, path, word, |edges| &edges.references);
        assert!(!keys.is_empty(), "no reference covers {word} in {path}");
        targets(files, path, &keys[0])
    }

    /// `word` 在 `text` 里第一次出现的位置，格式与 [`targets`] 一致。
    fn where_is(path: &str, text: &str, word: &str) -> String {
        let at = text.find(word).unwrap();
        let before = &text[..at];
        let line = before.matches('\n').count();
        let column = before.rsplit('\n').next().unwrap().encode_utf16().count();
        format!("{path}:{line}:{column}")
    }

    fn parent_names(parents: &[Parent]) -> Vec<&str> {
        parents.iter().map(|parent| parent.name.as_str()).collect()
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
        assert_eq!(parent_names(&model.types[0].parents), ["Base", "Runnable"]);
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

        assert_eq!(keys_at(&files, "Child.java", "run", |edges| &edges.markers), ["all.a.Child#run()", "super.a.Base#run()"]);
        assert_eq!(targets(&files, "Child.java", "super.a.Base#run()"), [where_is("Base.java", base, "run")]);

        assert_eq!(keys_at(&files, "Base.java", "run", |edges| &edges.markers), ["all.a.Base#run()"]);
        assert_eq!(marker_targets(&files, "Base.java", "run"), [where_is("Child.java", child, "run")]);

        assert_eq!(reference_targets(&files, "Demo.java", "run"), [where_is("Base.java", base, "run")]);
    }

    #[test]
    fn every_implementation_is_a_target_of_the_down_arrow() {
        let base = "package a;\ninterface Base {\n  void run();\n}\n";
        let one = "package a;\nclass One implements Base {\n  public void run() {}\n}\n";
        let two = "package a;\nclass Two implements Base {\n  public void run() {}\n}\n";
        let files = [index("Base.java", base), index("One.java", one), index("Two.java", two)];
        assert_eq!(
            marker_targets(&files, "Base.java", "run"),
            [where_is("One.java", one, "run"), where_is("Two.java", two, "run")]
        );
    }

    #[test]
    fn an_indirect_implementation_is_a_target_of_the_down_arrow() {
        let root = "package a;\nabstract class Root {\n  abstract void run();\n}\n";
        let base = "package a;\nabstract class Base extends Root {\n}\n";
        let child = "package a;\nclass Child extends Base {\n  public void run() {}\n}\n";
        let files = [index("Root.java", root), index("Base.java", base), index("Child.java", child)];
        assert_eq!(marker_targets(&files, "Root.java", "run"), [where_is("Child.java", child, "run")]);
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
        assert_eq!(marker_targets(&files, "Base.java", "run"), expected);
    }

    #[test]
    fn a_method_the_parent_does_not_declare_has_no_up_arrow() {
        let base = "package a;\ninterface Base {\n  void run();\n}\n";
        let child = "package a;\nclass Child implements Base {\n  public void run() {}\n  public void close() {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        let up = keys_at(&files, "Child.java", "close", |edges| &edges.markers);
        assert_eq!(up, ["all.a.Child#close()", "super.a.Base#close()"]);
        // 向上箭头解析不到目标，宿主就不显示它。
        assert!(targets(&files, "Child.java", &up[1]).is_empty());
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
        assert_eq!(keys_at(&files, "a/Child.java", "run", |edges| &edges.markers), ["all.a.Child#run()", "super.b.Base#run()"]);
        assert_eq!(targets(&files, "a/Child.java", "super.b.Base#run()"), [where_is("b/Base.java", other, "run")]);
    }

    #[test]
    fn bean_marker_reaches_every_definition() {
        let service = "package a;\n@Service\nclass UserService {\n}\n";
        let config = "package a;\nclass Config {\n  @Bean\n  UserService users() { return null; }\n}\n";
        let demo = "package a;\nclass Demo {\n  @Autowired\n  UserService users;\n}\n";
        let files = [index("UserService.java", service), index("Config.java", config), index("Demo.java", demo)];
        let expected = [where_is("Config.java", config, "users"), where_is("UserService.java", service, "UserService")];
        assert_eq!(marker_targets(&files, "Demo.java", "users"), expected);
    }

    #[test]
    fn a_same_named_class_in_another_package_is_not_the_bean_target() {
        let service = "package a;\n@Service\nclass UserService {\n}\n";
        let plain = "package b;\nclass UserService {\n}\n";
        let demo = "package b;\nclass Demo {\n  @Autowired\n  UserService users;\n}\n";
        let files = [index("a/UserService.java", service), index("b/UserService.java", plain), index("b/Demo.java", demo)];
        assert_eq!(marker_targets(&files, "b/Demo.java", "users"), [where_is("b/UserService.java", plain, "UserService")]);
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
        assert_eq!(marker_targets(&files, "Demo.java", "users").len(), 2);
    }

    #[test]
    fn an_interface_typed_field_points_to_its_implementation() {
        let api = "package a;\ninterface UserService {\n}\n";
        let impl_ = "package a;\n@Service\nclass UserServiceImpl implements UserService {\n}\n";
        let demo = "package a;\nclass Demo {\n  @Autowired\n  UserService users;\n}\n";
        let files = [index("UserService.java", api), index("UserServiceImpl.java", impl_), index("Demo.java", demo)];
        assert_eq!(marker_targets(&files, "Demo.java", "users"), [where_is("UserServiceImpl.java", impl_, "UserServiceImpl")]);
    }

    #[test]
    fn an_implementation_behind_an_abstract_class_is_still_found() {
        let api = "package a;\ninterface UserService {\n}\n";
        let base = "package a;\nabstract class BaseUserService implements UserService {\n}\n";
        let impl_ = "package a;\n@Service\nclass UserServiceImpl extends BaseUserService {\n}\n";
        let demo = "package a;\nclass Demo {\n  @Autowired\n  UserService users;\n}\n";
        let files = [index("UserService.java", api), index("BaseUserService.java", base), index("UserServiceImpl.java", impl_), index("Demo.java", demo)];
        let expected = [where_is("UserService.java", api, "UserService"), where_is("UserServiceImpl.java", impl_, "UserServiceImpl")];
        assert_eq!(marker_targets(&files, "Demo.java", "users"), expected);
    }

    #[test]
    fn a_declaration_with_a_throws_clause_gets_both_arrows() {
        let api = "package a;\ninterface TasksService {\n  TaskVO query() throws Exception;\n}\n";
        let impl_ = "package a;\nclass TasksServiceImpl implements TasksService {\n  public TaskVO query() throws Exception { return null; }\n}\n";
        let files = [index("TasksService.java", api), index("TasksServiceImpl.java", impl_)];
        assert_eq!(marker_targets(&files, "TasksService.java", "query"), [where_is("TasksServiceImpl.java", impl_, "query")]);
        assert_eq!(keys_at(&files, "TasksServiceImpl.java", "query", |edges| &edges.markers), ["all.a.TasksServiceImpl#query()", "super.a.TasksService#query()"]);
        assert_eq!(targets(&files, "TasksServiceImpl.java", "super.a.TasksService#query()"), [where_is("TasksService.java", api, "query")]);
    }

    #[test]
    fn enum_methods_are_indexed() {
        let text = "package a;\nenum YesNo {\n    YES(\"1\"),\n    NO(\"0\");\n\n    private String code;\n\n    public String getCode() {\n        return code;\n    }\n}\n";
        let demo = "package a;\nclass Demo {\n  void go(YesNo yesNo) {\n    yesNo.getCode();\n  }\n}\n";
        let files = [index("YesNo.java", text), index("Demo.java", demo)];
        assert_eq!(reference_targets(&files, "Demo.java", "getCode"), [where_is("YesNo.java", text, "getCode")]);
        // 带参数的枚举常量不是方法。
        assert!(!files[0].2.definitions.iter().any(|anchor| anchor.key.contains("#NO/") || anchor.key.contains("#YES/")));
    }

    #[test]
    fn type_arguments_are_not_parents() {
        let text = "package a;\nimport b.Base;\nclass Child<T extends Runnable> extends Base<Tasks, Long> {\n  public void run() {}\n}\n";
        let (_, _, edges) = index("Child.java", text);
        let up: Vec<&str> = edges.markers.iter().filter(|anchor| anchor.key.starts_with("super.")).map(|anchor| anchor.key.as_str()).collect();
        assert_eq!(up, ["super.b.Base#run()"]);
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
        assert_eq!(reference_targets(&files, "Demo.java", "run"), [where_is("Base.java", base, "run")]);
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
        let declared: Vec<&str> = edges.definitions.iter().map(|anchor| anchor.key.as_str()).filter(|key| key.starts_with("a.Demo#handle(")).collect();
        assert_eq!(declared, ["a.Demo#handle(Order)"]);
        assert!(edges.references.iter().any(|anchor| anchor.key == "a.Order#save/0"));
    }

    #[test]
    fn a_generic_return_type_stays_in_the_index() {
        let base = "package a;\nimport java.util.List;\ninterface Base { List<String> find(); }\n";
        let child = "package a;\nimport java.util.List;\nclass Child implements Base {\n  public List<String> find() { return null; }\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        let (_, _, base_edges) = &files[0];
        assert!(base_edges.definitions.iter().any(|anchor| anchor.key == "a.Base#find()"));
        assert!(base_edges.markers.iter().any(|anchor| anchor.key.starts_with("all.")));
        assert_eq!(keys_at(&files, "Child.java", "find", |edges| &edges.markers), ["all.a.Child#find()", "super.a.Base#find()"]);
        assert_eq!(targets(&files, "Child.java", "super.a.Base#find()"), [where_is("Base.java", base, "find")]);
        assert_eq!(keys_at(&files, "Base.java", "find", |edges| &edges.markers), ["all.a.Base#find()"]);
        assert_eq!(marker_targets(&files, "Base.java", "find"), [where_is("Child.java", child, "find")]);
    }

    #[test]
    fn overloads_with_the_same_arity_do_not_share_a_key() {
        let base = "package a;\ninterface Base { void save(String s); }\n";
        let child = "package a;\nclass Child implements Base {\n  public void save(String s) {}\n  public void save(int n) {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        let supers = keys_at(&files, "Child.java", "save", |edges| &edges.markers);
        assert_eq!(supers, ["all.a.Child#save(String)", "super.a.Base#save(String)", "all.a.Child#save(int)", "super.a.Base#save(int)"]);
        // 只有 save(String) 是重写，save(int) 的向上箭头解析不到目标。
        assert_eq!(targets(&files, "Child.java", &supers[1]), [where_is("Base.java", base, "save")]);
        assert!(targets(&files, "Child.java", &supers[3]).is_empty());
        // 父类的向下箭头只指向 save(String)。
        assert_eq!(keys_at(&files, "Base.java", "save", |edges| &edges.markers), ["all.a.Base#save(String)"]);
        assert_eq!(marker_targets(&files, "Base.java", "save"), [where_is("Child.java", child, "save")]);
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
        assert_eq!(parent_names(&model.types[0].parents), ["Base"]);
    }

    #[test]
    fn every_alias_follows_the_host_rules() {
        // 宿主要求别名的前缀和目标都以 `#` 结尾，每个文件最多 256 条，否则丢弃整个文件的索引。
        let mut methods = String::new();
        for n in 0..130 {
            methods.push_str(&format!("  public void run{n}() {{}}\n"));
        }
        let text = format!("package a;\nclass Child extends Base implements Runnable, java.io.Serializable {{\n{methods}}}\n");
        let (_, _, edges) = index("Child.java", &text);
        for alias in &edges.aliases {
            assert!(alias.prefix.ends_with('#') && alias.target.ends_with('#'), "bad alias {} -> {}", alias.prefix, alias.target);
        }
        assert!(edges.aliases.len() <= 256, "{}", edges.aliases.len());
        for anchor in edges.definitions.iter().chain(&edges.references).chain(&edges.markers) {
            assert!(!anchor.key.is_empty() && anchor.key.len() <= 1024, "{}", anchor.key);
        }
        assert_eq!(parent_names(&parse_java(&text).types[0].parents), ["Base", "Runnable", "java.io.Serializable"]);
    }

    #[test]
    fn a_qualified_parent_name_is_resolved() {
        let base = "package b;\ninterface Base {\n  void run();\n}\n";
        let child = "package a;\nclass Child extends b.Base {\n  public void run() {}\n}\n";
        let files = [index("b/Base.java", base), index("a/Child.java", child)];
        assert_eq!(keys_at(&files, "a/Child.java", "run", |edges| &edges.markers), ["all.a.Child#run()", "super.b.Base#run()"]);
        assert_eq!(targets(&files, "a/Child.java", "super.b.Base#run()"), [where_is("b/Base.java", base, "run")]);
    }

    #[test]
    fn varargs_arrays_annotations_and_comments_do_not_change_the_signature() {
        let base = "package a;\ninterface Base {\n  void save(String... names);\n  void load(/* id */ @Size(max = 8) int id);\n  void take(String args[]);\n}\n";
        let child = "package a;\nclass Child implements Base {\n  public void save(String[] names) {}\n  public void load(@Size(max=8) final int id) {}\n  public void take(String[] args) {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        let save = keys_at(&files, "Child.java", "save", |edges| &edges.markers);
        assert_eq!(save, ["all.a.Child#save(String[])", "super.a.Base#save(String[])"]);
        assert_eq!(targets(&files, "Child.java", &save[1]), [where_is("Base.java", base, "save")]);
        let load = keys_at(&files, "Child.java", "load", |edges| &edges.markers);
        assert_eq!(load, ["all.a.Child#load(int)", "super.a.Base#load(int)"]);
        assert_eq!(targets(&files, "Child.java", &load[1]), [where_is("Base.java", base, "load")]);
        // C 风格的数组参数 `String args[]` 和 `String[] args` 是同一个签名。
        let take = keys_at(&files, "Child.java", "take", |edges| &edges.markers);
        assert_eq!(take, ["all.a.Child#take(String[])", "super.a.Base#take(String[])"]);
        assert_eq!(targets(&files, "Child.java", &take[1]), [where_is("Base.java", base, "take")]);
        assert_eq!(marker_targets(&files, "Base.java", "save"), [where_is("Child.java", child, "save")]);
        assert_eq!(marker_targets(&files, "Base.java", "load"), [where_is("Child.java", child, "load")]);
    }

    #[test]
    fn varargs_do_not_collide_with_a_method_without_parameters() {
        let text = "package a;\nclass Demo {\n  void save() {}\n  void save(String... names) {}\n}\n";
        let (_, _, edges) = index("Demo.java", text);
        let declared: Vec<&str> = edges.definitions.iter().map(|anchor| anchor.key.as_str()).filter(|key| key.starts_with("a.Demo#save(")).collect();
        assert_eq!(declared, ["a.Demo#save()", "a.Demo#save(String[])"]);
    }

    #[test]
    fn generic_static_private_and_final_methods_have_no_arrows() {
        let text = "package a;\nimport java.util.List;\nclass Demo extends Base {\n  static <T> List<T> of() { return null; }\n  private <T> T find(T id) { return null; }\n  public final <T> T build(T in) { return null; }\n  public <T> List<T> list() { return null; }\n}\n";
        let (_, _, edges) = index("Demo.java", text);
        let lines = |prefix: &str| -> Vec<u32> {
            edges.markers.iter().filter(|anchor| anchor.key.starts_with(prefix)).map(|anchor| anchor.range.start.line).collect()
        };
        // final 方法可以有向上箭头，只是不能被重写。
        assert_eq!(lines("super."), [5, 6]);
        assert_eq!(lines("all."), [6]);
    }

    #[test]
    fn a_generic_parent_method_links_to_its_concrete_override() {
        let base = "package a;\ninterface Base<T> {\n  void set(T value);\n}\n";
        let child = "package a;\nclass Child implements Base<String> {\n  public void set(String value) {}\n  public void set(Integer other) {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        // 父类把类型变量位置记作 `*`，子类按类型实参 String 对上它。精确的 key 解析不到，
        // 同参数个数但类型不在类型实参里的重载也解析不到，两边各只有一个能解析的箭头。
        let up = keys_at(&files, "Child.java", "set", |edges| &edges.markers);
        assert_eq!(up, ["all.a.Child#set(String)", "super.a.Base#set(String)", "super.a.Base#set(*)", "all.a.Child#set(Integer)", "super.a.Base#set(Integer)"]);
        assert!(targets(&files, "Child.java", &up[1]).is_empty());
        assert_eq!(targets(&files, "Child.java", &up[2]), [where_is("Base.java", base, "set")]);
        assert!(targets(&files, "Child.java", &up[4]).is_empty());
        let down = keys_at(&files, "Base.java", "set", |edges| &edges.markers);
        assert_eq!(down, ["all.a.Base#set(T)", "all.a.Base#set(*)"]);
        assert!(targets(&files, "Base.java", &down[0]).is_empty());
        assert_eq!(targets(&files, "Base.java", &down[1]), [where_is("Child.java", child, "set")]);
    }

    #[test]
    fn a_generic_child_matches_its_parent_by_type_variable_name() {
        let base = "package a;\ninterface Base<T> {\n  void set(T value);\n}\n";
        let child = "package a;\nclass Child<T> implements Base<T> {\n  public void set(T value) {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        // 泛型子类只按类型变量的名字匹配，不发布按类型实参推出的通配 key。
        // 它自己的方法参数落在它的类型变量上，所以它作为父类一侧仍然发布通配的向下箭头。
        let keys = keys_at(&files, "Child.java", "set", |edges| &edges.markers);
        assert_eq!(keys, ["all.a.Child#set(T)", "all.a.Child#set(*)", "super.a.Base#set(T)"]);
        assert_eq!(targets(&files, "Child.java", &keys[2]), [where_is("Base.java", base, "set")]);
        assert_eq!(targets(&files, "Base.java", "all.a.Base#set(T)"), [where_is("Child.java", child, "set")]);
    }

    #[test]
    fn a_generic_injected_field_gets_its_bean_icon() {
        let page = "package a;\n@Component\nclass Page<T> {\n}\n";
        let demo = "package a;\nclass Demo {\n  @Autowired\n  Page<User> users;\n}\n";
        let files = [index("Page.java", page), index("Demo.java", demo)];
        assert_eq!(marker_targets(&files, "Demo.java", "users"), [where_is("Page.java", page, "Page")]);
    }
}
