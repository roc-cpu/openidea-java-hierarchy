//! Java 方法的父子类跳转，以及按接收者类型精确跳到同名方法。
//!
//! 跳转关系全部在后台索引里发布，由宿主直接解析，编辑时不再让插件去搜索项目。
//! 每个方法发布两个定义：`全限定类名#方法名(参数类型)` 关联重写关系，参数类型解析成规范的全限定名，
//! 包名、导入和 `java.lang` 都算进去，不同包里的同名类型不会混在一起；
//! `全限定类名#方法名/参数个数` 解析调用点。向上箭头、向下箭头和 Spring Bean 图标是带前缀的
//! marker：宿主先找同 key 的定义，找不到时把第一个 `#` 之前的部分按别名改写后再找。
//! 别名的前缀和目标都必须以 `#` 结尾，否则宿主丢弃整个文件的索引。
//! 参数里的类型变量按序号记：声明类型的第 i 个类型变量记作 `$i`，方法自己的第 i 个记作 `#i`。
//! 子类按父类类型实参的位置把变量换回去，`implements Base<String, Integer>` 的第 j 个实参对应
//! 父类的第 j 个类型变量。
//! 补全项使用 `!` 前缀，排在语言服务结果之前。

use openidea_plugin::indexing::{Alias, Anchor, Document as IndexDocument, DocumentIndexer, Edges};
use openidea_plugin::providers::{CompletionItem, CompletionKind, Document, Providers};
use openidea_plugin::{Error, Invocation, Plugin, Position, Project, Range, host, register_plugin};

/// 补全一次最多读取的声明文件数，编辑器回调超过 50ms 的结果会被丢弃。
const MAX_TYPE_FILES: usize = 8;

/// 可以出现在方法声明开头的修饰符。修饰符后面的 `<T>` 是方法自己的类型参数，不属于它。
const MODIFIERS: [&str; 9] = [
    "public",
    "private",
    "protected",
    "static",
    "final",
    "abstract",
    "synchronized",
    "native",
    "default",
];

#[derive(Default)]
pub struct Hierarchy;

impl Plugin for Hierarchy {
    fn run_command(
        &mut self,
        id: &str,
        _ctx: &Invocation,
        _arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        Err(format!("unknown command {id}").into())
    }
}

register_plugin!(Hierarchy, providers, indexing);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Parent {
    name: String,
    /// 父类的类型实参，按位置对应父类的类型参数：`extends Base<String>` 得到 `String`。
    /// 解析不出类型的通配符记为空串，后面的实参才不会错位。
    arguments: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TypeDecl {
    name: String,
    kind: TypeKind,
    /// 类或接口名的范围。
    name_range: Range,
    range: Range,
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
    /// 擦除后的形参类型，包名保留。重载按这个区分，不只看参数个数。
    parameter_erasures: Vec<String>,
    /// 方法自己的类型参数名：`<T> T find(T id)` 得到 `T`。
    type_parameters: Vec<String>,
    /// 按类型参数位置保存首个上界的擦除类型，无界参数的上界是 `java.lang.Object`。
    type_bounds: Vec<String>,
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
    /// 按需导入的包名：import java.util.* 得到 java.util。
    on_demand: Vec<String>,
    types: Vec<TypeDecl>,
    calls: Vec<Call>,
}

impl DocumentIndexer for Hierarchy {
    fn index(&mut self, doc: &IndexDocument) -> Edges {
        let model = parse_java(&doc.text);
        // 同包类型优先于按需导入：用项目符号索引确认同包是否真的存在该类型。
        let project = host::project_of(&doc.path);
        // 包名在路径里是目录分隔的：com.api 对应 /com/api/，不是 /com.api/。
        let package_path = model.package.replace('.', "/");
        let same_package = |name: &str| -> bool {
            let Some(project) = &project else {
                return false;
            };
            let Ok(symbols) = project.symbols(name, 50) else {
                return false;
            };
            symbols.iter().any(|symbol| {
                symbol.name == name
                    && matches!(
                        symbol.kind.as_str(),
                        "class" | "interface" | "enum" | "record" | "annotation"
                    )
                    && (model.package.is_empty()
                        || symbol.container.as_deref() == Some(model.package.as_str())
                        || symbol
                            .location
                            .path
                            .contains(&format!("/{}/", package_path)))
            })
        };
        let mut edges = Edges::default();
        for ty in &model.types {
            let owner = qualify(&model.package, &ty.name);
            let parents: Vec<(String, Vec<String>)> = ty
                .parents
                .iter()
                .filter_map(|parent| {
                    Some((
                        resolve_type_name(&model, &parent.name)?,
                        parent.arguments.clone(),
                    ))
                })
                .collect();
            let parent_names: Vec<&str> = parents.iter().map(|(name, _)| name.as_str()).collect();
            // 父类方法上的向下箭头以 `all.<父类>#成员` 为 key。每个子类为它的父类登记两条别名：
            // 一条指向 `sub.<父类>#成员`，那里的定义是直接重写该方法的方法，一次查找全部列出；
            // 另一条指向 `all.<本类>#成员`，让同一个箭头继续沿子类往下找，间接的实现也能找到。
            for parent in &parent_names {
                edges
                    .aliases
                    .push(alias(&format!("all.{parent}#"), &format!("sub.{parent}#")));
                edges
                    .aliases
                    .push(alias(&format!("all.{parent}#"), &format!("all.{owner}#")));
            }
            // Only inheritable instance methods live in the super namespace.
            // Forward an undeclared method to ancestors, never to private/static definitions.
            for parent in &parent_names {
                edges.aliases.push(alias(
                    &format!("super.{owner}#"),
                    &format!("super.{parent}#"),
                ));
            }
            // 本类没有声明的方法沿 `<父类>#` 的别名继续向上找，继承来的成员也能找到。
            for parent in &parent_names {
                edges
                    .aliases
                    .push(alias(&format!("{owner}#"), &format!("{parent}#")));
            }
            for method in &ty.methods {
                let types = canonical_parameters(&model, &ty.type_parameters, method, &same_package);
                let candidates =
                    parameter_candidate_lists(&model, &ty.type_parameters, method, &same_package);
                let mut members = member_candidates(&method.name, &candidates);
                if members.is_empty() {
                    members.push(member(&method.name, &types));
                }
                // 按需导入的类型有多个候选规范名，逐个发布定义，宿主会命中真实声明的那一个。
                for member in &members {
                    edges
                        .definitions
                        .push(anchor(&format!("{owner}#{member}"), method.name_range));
                }
                edges.definitions.push(anchor(
                    &call_key(&owner, &method.name, method.parameters),
                    method.name_range,
                ));
                if method.overridable {
                    let positional = declared_positional(
                        &method.name,
                        &types,
                        &ty.type_parameters,
                        &method.type_parameters,
                    );
                    let super_member = positional
                        .clone()
                        .unwrap_or_else(|| member(&method.name, &types));
                    // 所有候选都发布向下标记，保持关系命名空间一致。
                    for member in &members {
                        edges
                            .markers
                            .push(anchor(&format!("all.{owner}#{member}"), method.name_range));
                        if member != &super_member {
                            edges
                                .definitions
                                .push(anchor(&format!("super.{owner}#{member}"), method.name_range));
                        }
                    }
                    edges.definitions.push(anchor(
                        &format!("super.{owner}#{super_member}"),
                        method.name_range,
                    ));
                    // 参数里有类型变量的方法再发布一个按序号记变量的 key，子类用具体类型重写它时对得上。
                    // 这样的方法不再让精确的 key 参与关联，否则变量名恰好相同时会出现两个都能解析的箭头。
                    if let Some(positional) = positional {
                        edges
                            .definitions
                            .push(anchor(&format!("{owner}#{positional}"), method.name_range));
                        edges.markers.push(anchor(
                            &format!("all.{owner}#{positional}"),
                            method.name_range,
                        ));
                    }
                    let erased =
                        erased_method_parameters(&model, &ty.type_parameters, method, &types);
                    if erased != types {
                        // 非泛型子方法可以重写泛型父方法的擦除签名，反向不成立。
                        // 只在声明侧发布擦除 key，不为泛型子方法增加擦除后的向上引用。
                        let erased_key = format!("{owner}#{}", member(&method.name, &erased));
                        edges
                            .definitions
                            .push(anchor(&erased_key, method.name_range));
                        edges
                            .definitions
                            .push(anchor(&format!("super.{erased_key}"), method.name_range));
                        edges
                            .markers
                            .push(anchor(&format!("all.{erased_key}"), method.name_range));
                    }
                }
                if method.overriding {
                    for (parent, arguments) in &parents {
                        // 父类的类型实参按位置对应父类的类型参数。
                        let arguments: Vec<String> = arguments
                            .iter()
                            .map(|argument| canonical_type(&model, &ty.type_parameters, argument))
                            .collect();
                        let substituted = substituted_members(
                            &method.name,
                            &types,
                            &ty.type_parameters,
                            &method.type_parameters,
                            &arguments,
                        );
                        let mut parent_members = members.clone();
                        for member in substituted
                            .into_iter()
                            .filter(|member| member.contains('$') || member.contains('#'))
                        {
                            if !parent_members.contains(&member) {
                                parent_members.push(member);
                            }
                        }
                        parent_members.truncate(16);
                        for member in &parent_members {
                            let parent_key = format!("{parent}#{member}");
                            edges
                                .references
                                .push(anchor(&format!("super.{parent_key}"), method.name_range));
                            edges
                                .markers
                                .push(anchor(&format!("super.{parent_key}"), method.name_range));
                            edges
                                .definitions
                                .push(anchor(&format!("sub.{parent_key}"), method.name_range));
                        }
                    }
                }
                if method.bean && !method.return_type.is_empty() {
                    if let Some(qualified) =
                        resolve_type_name(&model, &without_type_arguments(&method.return_type))
                    {
                        edges.definitions.push(position(
                            &format!("bean.{qualified}#bean"),
                            method.name_range.start,
                        ));
                    }
                }
            }
            // 注入字段的图标以 `bean.<类型>#bean` 为 key：先找这个类型的 Bean，找不到时经别名落到
            // `type.<类型>#bean` 的声明上，再沿子类继续找，间接实现的 Bean 也能找到。
            edges
                .definitions
                .push(anchor(&format!("type.{owner}#bean"), ty.name_range));
            edges
                .aliases
                .push(alias(&format!("bean.{owner}#"), &format!("type.{owner}#")));
            for parent in &parent_names {
                edges
                    .aliases
                    .push(alias(&format!("bean.{parent}#"), &format!("bean.{owner}#")));
            }
            if is_bean(&ty.annotations) {
                // 带注解的类是它自身类型的 Bean，也是它父类类型的 Bean。
                edges
                    .definitions
                    .push(anchor(&format!("bean.{owner}#bean"), ty.name_range));
                for parent in &parent_names {
                    edges.definitions.push(position(
                        &format!("bean.{parent}#bean"),
                        ty.name_range.start,
                    ));
                }
            }
            for field in &ty.fields {
                if !is_injection(&field.annotations) {
                    continue;
                }
                let Some(owner) = resolve_type_name(&model, &field.type_name) else {
                    continue;
                };
                // 只发布 marker，不发布引用：marker 不参与 Find Usages 和重命名，字段名不会和类名连在一起。
                edges
                    .markers
                    .push(anchor(&format!("bean.{owner}#bean"), field.name_range));
            }
        }
        for call in &model.calls {
            let Some(owner) = receiver_type(&model, call.name_range.start, &call.receiver) else {
                continue;
            };
            edges.references.push(anchor(
                &call_key(&owner, &call.name, call.parameters),
                call.name_range,
            ));
        }
        limit_edges(edges)
    }
}

/// API 1.x rejects the entire document when any of these budgets is exceeded.
/// Keep a valid partial index instead of losing every method in a large file.
fn limit_edges(mut edges: Edges) -> Edges {
    let mut bytes = 2 << 20;
    let mut aliases = 256usize;
    edges.aliases.retain(|alias| {
        let size = alias.prefix.len() + alias.target.len();
        if aliases == 0 || alias.prefix.len() > 1024 || alias.target.len() > 1024 || size > bytes {
            return false;
        }
        aliases -= 1;
        bytes -= size;
        true
    });
    let mut names = 4096usize;
    for anchors in [&mut edges.definitions, &mut edges.references] {
        anchors.retain(|anchor| retain_anchor(anchor, &mut names, &mut bytes));
    }
    let mut markers = 4096usize;
    edges
        .markers
        .retain(|anchor| retain_anchor(anchor, &mut markers, &mut bytes));
    edges
}

fn retain_anchor(anchor: &Anchor, remaining: &mut usize, bytes: &mut usize) -> bool {
    let size = anchor.key.len() + 32;
    if *remaining == 0 || anchor.key.is_empty() || anchor.key.len() > 1024 || size > *bytes {
        return false;
    }
    *remaining -= 1;
    *bytes -= size;
    true
}

impl Providers for Hierarchy {
    fn completion(
        &mut self,
        doc: &Document,
        at: Position,
        _trigger: Option<&str>,
    ) -> Vec<CompletionItem> {
        let Some(call) = call_being_typed(&doc.text, at) else {
            return Vec::new();
        };
        let model = parse_java(&doc.text);
        let Some(owner) = receiver_type(&model, at, &call.receiver) else {
            return Vec::new();
        };
        let Some(project) = host::project_of(&doc.path) else {
            return Vec::new();
        };
        methods_named(&project, &owner, &call.name)
            .into_iter()
            .map(|(path, method)| {
                let label = format!(
                    "精确 {}#{}{}",
                    owner,
                    method.name,
                    param_label(&method.parameter_text)
                );
                let mut item = CompletionItem::new(&label, CompletionKind::Method);
                item.detail = Some(file_name(&path));
                item.insert_text = method.name.clone();
                item.filter_text = Some(method.name.clone());
                item.sort_text = Some(format!("!{}", method.name));
                item.replace = Some(call.name_range);
                item.documentation = Some(format!(
                    "按接收者类型 `{owner}` 匹配，不会列出其他同名方法。"
                ));
                item
            })
            .collect()
    }
}

fn parse_field(cursor: &mut Cursor) -> Option<Vec<FieldDecl>> {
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
        if cursor.rest().starts_with(';')
            || cursor.rest().starts_with('=')
            || cursor.rest().starts_with(',')
        {
            break;
        }
        if cursor.rest().starts_with(['(', '{', '}']) || cursor.rest().is_empty() {
            restore(cursor, saved);
            return None;
        }
        // 读完整个类型，泛型字段才不会半路丢弃；读不了就退回原处。
        let Some((token, token_end, _)) = read_type_token(cursor) else {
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
    let mut name = tokens.pop()?;
    // 泛型实参不参与类型解析，List<User> 的类型就是 List；数组字段按元素类型解析。
    let type_name = without_type_arguments(&tokens.pop()?)
        .trim_end_matches("[]")
        .to_owned();
    if !is_ident(&name) || !type_name.split('.').all(is_ident) {
        restore(cursor, saved);
        return None;
    }
    // 一个声明可以带多个逗号分隔的变量，如 UserService first, second;。
    let mut fields = Vec::new();
    let mut end = name_end;
    loop {
        fields.push(FieldDecl {
            name: name.clone(),
            name_range: Range::new(shift_back(end, &name), end),
            type_name: type_name.clone(),
            annotations: annotations.clone(),
        });
        // 跳过初始化表达式，括号/花括号里的逗号和分号不算声明符分隔。
        let mut depth = 0i32;
        loop {
            cursor.skip_gap();
            if cursor.rest().is_empty() {
                break;
            }
            if depth == 0 && cursor.rest().starts_with([',', ';']) {
                break;
            }
            let Some(ch) = cursor.bump() else {
                break;
            };
            match ch {
                '(' | '{' | '[' => depth += 1,
                ')' | '}' | ']' => depth -= 1,
                _ => {}
            }
        }
        if cursor.rest().starts_with(',') {
            cursor.bump();
            cursor.skip_gap();
            let Some((next, next_end, _)) = read_type_token(cursor) else {
                break;
            };
            if !is_ident(&next) {
                break;
            }
            name = next;
            end = next_end;
            continue;
        }
        break;
    }
    if cursor.rest().starts_with(';') {
        cursor.bump();
    }
    Some(fields)
}

fn annotations_in(header: &str) -> Vec<String> {
    let mut cursor = Cursor::new(header);
    let mut annotations = Vec::new();
    while !cursor.rest().is_empty() {
        cursor.skip_gap();
        if cursor.rest().starts_with('@') {
            cursor.bump();
            let name = read_dotted(&mut cursor);
            let simple = simple_name(&name);
            if is_bean_name(simple) {
                annotations.push(simple.to_owned());
            }
            skip_balanced(&mut cursor);
        } else {
            cursor.bump();
        }
    }
    annotations
}

fn is_bean_name(name: &str) -> bool {
    matches!(
        name,
        "Component"
            | "Service"
            | "Repository"
            | "Controller"
            | "RestController"
            | "Configuration"
            | "Bean"
    )
}

fn is_bean(annotations: &[String]) -> bool {
    annotations.iter().any(|name| is_bean_name(name))
}

fn is_injection(annotations: &[String]) -> bool {
    annotations
        .iter()
        .any(|name| matches!(name.as_str(), "Autowired" | "Inject" | "Resource"))
}

fn anchor(key: &str, range: Range) -> Anchor {
    Anchor {
        key: key.into(),
        range,
    }
}

/// 只用来跳转的定义。范围是空的，不覆盖任何名字，所以不会成为 Find Usages 或重命名的范围。
fn position(key: &str, at: Position) -> Anchor {
    Anchor {
        key: key.into(),
        range: Range::new(at, at),
    }
}

/// 让 key `prefix` 加成员名解析到 `target` 加成员名。
fn alias(prefix: &str, target: &str) -> Alias {
    Alias {
        prefix: prefix.into(),
        target: target.into(),
    }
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
        let Ok(text) = read_project(project, &symbol.location.path) else {
            continue;
        };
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
    let relative = path
        .strip_prefix(&root)
        .unwrap_or(path)
        .trim_start_matches('/');
    project.read_file(relative)
}

fn qualify(package: &str, name: &str) -> String {
    if package.is_empty() {
        name.to_owned()
    } else {
        format!("{package}.{name}")
    }
}

fn simple_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn param_label(parameter_text: &str) -> String {
    let inner = parameter_text
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(')');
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
        .or_else(|| field_type(model, at, receiver));
    if let Some(declared) = declared {
        return resolve_type_name(model, &declared);
    }
    // 没有声明过的名字，按 Java 命名习惯只把大写开头的当作类型名。
    receiver
        .starts_with(|c: char| c.is_ascii_uppercase())
        .then(|| resolve_type_name(model, receiver))
        .flatten()
}

/// 位置 `at` 所在的方法。
fn method_at<'a>(model: &'a FileModel, at: Position) -> Option<&'a MethodDecl> {
    model
        .types
        .iter()
        .flat_map(|ty| ty.methods.iter())
        .find(|method| contains(method.range, at))
}

fn contains(range: Range, at: Position) -> bool {
    range.start <= at && at <= range.end
}

/// 把类型解析成全限定名：带包名的原样返回，否则查导入和本文件里声明的类型。查不到返回 `None`。
/// 带点的类型名：第一段是已知类型时补上包名，否则原样返回。
/// 这样 Outer.Inner 能变成 a.Outer.Inner，而 java.util.Map.Entry 不会被误改。
fn resolve_dotted(model: &FileModel, name: &str) -> Option<String> {
    let (first, rest) = name.split_once('.')?;
    let resolved = if let Some((_, qualified)) =
        model.imports.iter().find(|(simple, _)| simple == first)
    {
        qualified.clone()
    } else if model.types.iter().any(|ty| ty.name == first) {
        qualify(&model.package, first)
    } else if JAVA_LANG.contains(&first) {
        format!("java.lang.{first}")
    } else {
        return Some(name.to_owned());
    };
    Some(format!("{resolved}.{rest}"))
}

fn resolve_type(model: &FileModel, name: &str) -> Option<String> {
    if name.contains('.') {
        return resolve_dotted(model, name);
    }
    // 单类型导入优先于同包类型和按需导入。
    if let Some((_, qualified)) = model.imports.iter().find(|(simple, _)| simple == name) {
        return Some(qualified.clone());
    }
    if model.types.iter().any(|ty| ty.name == name) {
        return Some(qualify(&model.package, name));
    }
    // java.lang.* 是隐式按需导入，已知类型优先按它解析，避免 import java.util.*
    // 把 String 之类的类型推到不存在的 java.util.String 上。
    if JAVA_LANG.contains(&name) {
        return Some(format!("java.lang.{name}"));
    }
    // 按需导入：按包名排序，已知 JDK 类型直接确定；其余只有一个候选时才能确定。
    let mut packages: Vec<&String> = model.on_demand.iter().collect();
    packages.sort();
    if let Some(package) = packages
        .iter()
        .find(|package| jdk_package(name) == Some(package.as_str()))
    {
        return Some(qualify(package.as_str(), name));
    }
    let candidates: Vec<String> = packages
        .iter()
        .map(|package| qualify(package.as_str(), name))
        .collect();
    if candidates.len() == 1 {
        return Some(candidates[0].clone());
    }
    None
}

/// 父类、字段和返回类型用的解析：单类型导入和本文件声明优先，其余按同包处理。
/// 不引入按需导入候选，避免同包类型被 import java.util.* 抢走（参数类型由 type_candidates 处理）。
fn resolve_type_name(model: &FileModel, name: &str) -> Option<String> {
    // 数组字段/返回值按元素类型解析。
    let name = name.trim_end_matches("[]");
    if name.contains('.') {
        return resolve_dotted(model, name);
    }
    if let Some((_, qualified)) = model.imports.iter().find(|(simple, _)| simple == name) {
        return Some(qualified.clone());
    }
    Some(qualify(&model.package, name))
}

/// `java.lang` 里常出现在参数位置的类型。单个文件里查不到 `java.lang` 有哪些类，靠这张表补包名，
/// 否则不同包里的两个文件会给 `String` 推出不同的包名，重写关系就对不上。
const JAVA_LANG: &[&str] = &[
    "Appendable",
    "AutoCloseable",
    "CharSequence",
    "Cloneable",
    "Comparable",
    "Iterable",
    "Readable",
    "Runnable",
    "Thread",
    "ThreadGroup",
    "ThreadLocal",
    "InheritableThreadLocal",
    "Runtime",
    "Process",
    "ProcessBuilder",
    "ProcessHandle",
    "Class",
    "ClassLoader",
    "ClassValue",
    "Enum",
    "Record",
    "Object",
    "Package",
    "Module",
    "ModuleLayer",
    "System",
    "Math",
    "StrictMath",
    "Number",
    "Byte",
    "Short",
    "Integer",
    "Long",
    "Float",
    "Double",
    "Boolean",
    "Character",
    "String",
    "StringBuffer",
    "StringBuilder",
    "Void",
    "StackWalker",
    "Exception",
    "RuntimeException",
    "ArithmeticException",
    "ArrayStoreException",
    "ClassCastException",
    "IllegalArgumentException",
    "IllegalThreadStateException",
    "NumberFormatException",
    "IllegalMonitorStateException",
    "IllegalStateException",
    "UnsupportedOperationException",
    "TypeNotPresentException",
    "NullPointerException",
    "IndexOutOfBoundsException",
    "ArrayIndexOutOfBoundsException",
    "StringIndexOutOfBoundsException",
    "NegativeArraySizeException",
    "CloneNotSupportedException",
    "InterruptedException",
    "ReflectiveOperationException",
    "ClassNotFoundException",
    "NoSuchMethodException",
    "NoSuchFieldException",
    "InstantiationException",
    "IllegalAccessException",
    "SecurityException",
    "Error",
    "VirtualMachineError",
    "InternalError",
    "UnknownError",
    "OutOfMemoryError",
    "StackOverflowError",
    "NoClassDefFoundError",
    "LinkageError",
    "ExceptionInInitializerError",
    "IncompatibleClassChangeError",
    "AbstractMethodError",
    "UnsatisfiedLinkError",
    "VerifyError",
    "ClassCircularityError",
    "ThreadDeath",
    "AssertionError",
    "Deprecated",
    "FunctionalInterface",
    "Override",
    "SafeVarargs",
    "SuppressWarnings",
];

/// 常见 JDK 类型所在的包。多个按需导入同时存在时，用它确定唯一类型，
/// 保证参数身份与导入顺序无关（java.io 没有 List，List 一定是 java.util.List）。
const JDK_TYPES: &[(&str, &[&str])] = &[
    (
        "java.util",
        &[
            "List", "Map", "Set", "Collection", "Queue", "Deque", "ArrayList", "LinkedList",
            "HashMap", "LinkedHashMap", "TreeMap", "HashSet", "LinkedHashSet", "TreeSet",
            "ArrayDeque", "PriorityQueue", "Optional", "OptionalInt", "OptionalLong",
            "OptionalDouble", "Iterator", "ListIterator", "Random", "Scanner", "StringJoiner",
            "UUID", "Arrays", "Collections", "Objects", "Comparator", "Spliterator", "BitSet",
            "Calendar", "Date", "Timer", "TimerTask", "Vector", "Stack", "Hashtable",
            "Properties", "ResourceBundle", "Currency", "Locale", "EventObject",
        ],
    ),
    (
        "java.util.concurrent",
        &[
            "ExecutorService", "Executors", "Future", "CompletableFuture", "ConcurrentHashMap",
            "ConcurrentMap", "CountDownLatch", "CyclicBarrier", "Semaphore", "ThreadPoolExecutor",
            "ScheduledExecutorService", "TimeUnit", "Executor", "Callable", "FutureTask",
        ],
    ),
    (
        "java.util.function",
        &[
            "Function", "BiFunction", "Consumer", "BiConsumer", "Supplier", "Predicate",
            "BiPredicate", "UnaryOperator", "BinaryOperator",
        ],
    ),
    (
        "java.util.stream",
        &["Stream", "IntStream", "LongStream", "DoubleStream", "Collector", "Collectors"],
    ),
    (
        "java.util.regex",
        &["Pattern", "Matcher", "MatchResult"],
    ),
    (
        "java.util.logging",
        &[
            "Logger", "LogManager", "Handler", "ConsoleHandler", "FileHandler", "Level",
            "LogRecord", "Formatter", "SimpleFormatter", "XMLFormatter",
        ],
    ),
    (
        "java.io",
        &[
            "File", "InputStream", "OutputStream", "Reader", "Writer", "BufferedReader",
            "BufferedWriter", "FileReader", "FileWriter", "FileInputStream", "FileOutputStream",
            "ByteArrayInputStream", "ByteArrayOutputStream", "InputStreamReader",
            "OutputStreamWriter", "PrintWriter", "PrintStream", "IOException",
            "FileNotFoundException", "EOFException", "Serializable", "Closeable", "Flushable",
            "RandomAccessFile", "DataInputStream", "DataOutputStream", "ObjectInputStream",
            "ObjectOutputStream", "StringReader", "StringWriter", "CharArrayReader",
            "CharArrayWriter",
        ],
    ),
    (
        "java.nio",
        &[
            "ByteBuffer", "CharBuffer", "DoubleBuffer", "FloatBuffer", "IntBuffer", "LongBuffer",
            "ShortBuffer", "Buffer", "MappedByteBuffer",
        ],
    ),
    (
        "java.nio.file",
        &[
            "Path", "Paths", "Files", "FileVisitor", "SimpleFileVisitor", "FileVisitOption",
            "LinkOption", "StandardOpenOption", "CopyOption", "DirectoryStream", "WatchService",
            "WatchKey", "WatchEvent",
        ],
    ),
    (
        "java.nio.charset",
        &["Charset", "StandardCharsets", "CharsetEncoder", "CharsetDecoder", "CodingErrorAction"],
    ),
    (
        "java.net",
        &[
            "URL", "URI", "URLConnection", "HttpURLConnection", "Socket", "ServerSocket",
            "DatagramSocket", "InetAddress", "Inet4Address", "Inet6Address", "NetworkInterface",
            "Proxy", "Authenticator", "CookieManager", "HttpCookie", "MalformedURLException",
        ],
    ),
    (
        "java.net.http",
        &["HttpClient", "HttpRequest", "HttpResponse", "WebSocket"],
    ),
    (
        "java.time",
        &[
            "LocalDate", "LocalTime", "LocalDateTime", "ZonedDateTime", "OffsetDateTime",
            "Instant", "Duration", "Period", "Year", "YearMonth", "MonthDay", "DateTimeFormatter",
            "DateTimeFormatterBuilder", "ChronoUnit", "ZoneId", "ZoneOffset", "Clock", "DayOfWeek",
            "Month",
        ],
    ),
    (
        "java.math",
        &["BigInteger", "BigDecimal", "MathContext", "RoundingMode"],
    ),
    (
        "java.sql",
        &[
            "Date", "Time", "Timestamp", "Connection", "DriverManager", "Statement",
            "PreparedStatement", "CallableStatement", "ResultSet", "ResultSetMetaData",
            "SQLException", "Types", "Blob", "Clob", "NClob", "Array", "Struct", "Ref", "RowId",
            "SQLData", "SQLInput", "SQLOutput", "DatabaseMetaData", "ParameterMetaData",
        ],
    ),
    (
        "java.text",
        &[
            "DateFormat", "SimpleDateFormat", "NumberFormat", "DecimalFormat",
            "DecimalFormatSymbols", "MessageFormat", "ChoiceFormat", "Collator",
            "RuleBasedCollator", "ParsePosition", "FieldPosition", "Format",
        ],
    ),
    (
        "java.security",
        &[
            "MessageDigest", "Key", "KeyPair", "KeyPairGenerator", "PublicKey", "PrivateKey",
            "Signature", "SecureRandom", "NoSuchAlgorithmException", "InvalidKeyException",
            "NoSuchProviderException", "KeyStore", "Certificate",
        ],
    ),
    (
        "java.security.cert",
        &["X509Certificate", "Certificate", "CertificateFactory", "CRL", "X509CRL"],
    ),
    (
        "javax.crypto",
        &["Cipher", "Mac", "KeyGenerator", "SecretKey", "IvParameterSpec", "GCMParameterSpec"],
    ),
    (
        "javax.net.ssl",
        &["SSLContext", "SSLSocket", "SSLSocketFactory", "TrustManager", "X509TrustManager"],
    ),
    (
        "java.lang.reflect",
        &[
            "Field", "Method", "Constructor", "Modifier", "InvocationHandler", "Proxy", "Array",
            "Type", "ParameterizedType", "GenericArrayType", "WildcardType", "TypeVariable",
        ],
    ),
    (
        "java.lang.annotation",
        &["Annotation", "Retention", "Target", "Documented", "Inherited", "Repeatable"],
    ),
];

/// 按需导入里能唯一确定 name 的包；多个包都有同名类型时返回 None（Java 本身有歧义）。
fn jdk_package(name: &str) -> Option<&'static str> {
    JDK_TYPES
        .iter()
        .find(|(_, names)| names.contains(&name))
        .map(|(package, _)| *package)
}

fn is_primitive(name: &str) -> bool {
    matches!(
        name,
        "boolean" | "byte" | "short" | "int" | "long" | "char" | "float" | "double" | "void"
    )
}

/// 参数在重写关系里的规范类型，数组后缀保留。类型变量和基本类型保持原名；其余先按导入和本文件
/// 解析，再认 `java.lang`，都查不到时按同包处理。空串保持为空串。
fn canonical_type(model: &FileModel, type_variables: &[String], erasure: &str) -> String {
    let base = erasure.trim_end_matches("[]");
    let suffix = &erasure[base.len()..];
    let resolved =
        if erasure.is_empty() || type_variables.iter().any(|v| v == base) || is_primitive(base) {
            base.to_owned()
        } else if let Some(qualified) = resolve_type(model, base) {
            qualified
        } else if JAVA_LANG.contains(&base) {
            format!("java.lang.{base}")
        } else {
            qualify(&model.package, base)
        };
    format!("{resolved}{suffix}")
}

struct Cursor<'a> {
    text: &'a str,
    byte: usize,
    line: u32,
    character: u32,
}

impl<'a> Cursor<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            byte: 0,
            line: 0,
            character: 0,
        }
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

    fn skip_literal(&mut self) {
        if self.rest().starts_with("\"\"\"") {
            for _ in 0..3 {
                self.bump();
            }
            while !self.rest().is_empty() {
                if self.rest().starts_with("\"\"\"") {
                    for _ in 0..3 {
                        self.bump();
                    }
                    break;
                }
                if self.bump() == Some('\\') {
                    self.bump();
                }
            }
        } else if let Some(quote) = self.bump() {
            while let Some(ch) = self.bump() {
                if ch == '\\' {
                    self.bump();
                } else if ch == quote || ch == '\n' {
                    break;
                }
            }
        }
    }

    fn skip_gap(&mut self) {
        loop {
            let rest = self.rest();
            if rest.starts_with("//") {
                while let Some(ch) = self.bump() {
                    if ch == '\n' {
                        break;
                    }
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
                self.skip_literal();
            } else {
                break;
            }
        }
    }
}

fn parse_java(text: &str) -> FileModel {
    let mut cursor = Cursor::new(text);
    let mut model = FileModel {
        package: String::new(),
        imports: Vec::new(),
        on_demand: Vec::new(),
        types: Vec::new(),
        calls: Vec::new(),
    };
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
            // 静态导入的是成员不是类型，不能当成类型导入。
            let is_static = cursor.rest().starts_with("static ");
            if is_static {
                skip_word(&mut cursor, "static");
                cursor.skip_gap();
            }
            let imported = read_dotted(&mut cursor);
            // import a.b.* 的 * 不在 read_dotted 的标识符里，需要单独消费，
            // 否则它会被当成类型声明头的一部分，吞掉后面的导入。
            let wildcard = cursor.rest().starts_with('*');
            if wildcard {
                cursor.bump();
            }
            if !is_static {
                if wildcard {
                    if !imported.is_empty() {
                        model.on_demand.push(imported);
                    }
                } else if let Some(simple) = imported.rsplit('.').next() {
                    if simple != "*" {
                        model.imports.push((simple.to_owned(), imported));
                    }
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
    let range_start = cursor.position();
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
            if let Some(mut found) = parse_field(cursor) {
                fields.append(&mut found);
                continue;
            }
        }
        if cursor.rest().starts_with("new ") || cursor.rest().starts_with("new\t") {
            // 字段初始化里的 new Foo() { ... } 不是方法声明，整个 new 关键字跳过，
            // 匿名类体随后由花括号分支跳过。
            skip_word(cursor, "new");
            continue;
        }
        if cursor
            .rest()
            .starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        {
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
    Some(TypeDecl {
        name: type_name,
        kind,
        name_range,
        range: Range::new(range_start, cursor.position()),
        parents,
        type_parameters,
        methods,
        annotations,
        fields,
    })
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
    let mut name_end = cursor.position();
    let mut type_parameters: Vec<String> = Vec::new();
    let mut type_bounds = Vec::new();
    // 没有修饰符的方法，类型参数直接写在最前面：`<T> T find(T id)`。
    if cursor.rest().starts_with('<') {
        match read_type_arguments(cursor) {
            Some(dropped) => {
                type_parameters = type_names(&dropped);
                type_bounds = method_type_bounds(&dropped);
            }
            None => {
                restore(cursor, saved);
                return None;
            }
        }
    }
    loop {
        cursor.skip_gap();
        if cursor.rest().starts_with('(') {
            break;
        }
        if cursor.rest().starts_with(['{', '}', ';', '=']) || cursor.rest().is_empty() {
            restore(cursor, saved);
            return None;
        }
        let Some((token, token_end, dropped)) = read_type_token(cursor) else {
            restore(cursor, saved);
            return None;
        };
        name_end = token_end;
        if let Some(dropped) = dropped {
            // 修饰符后面的 `<T, R>` 是方法自己的类型参数。
            type_parameters = type_names(&dropped);
            type_bounds = method_type_bounds(&dropped);
        }
        tokens.push(token);
        if tokens.len() > 16 {
            restore(cursor, saved);
            return None;
        }
    }
    let name = tokens.last()?.clone();
    let return_type = tokens
        .iter()
        .rev()
        .skip(1)
        .next()
        .cloned()
        .unwrap_or_default();
    let bean = annotations.iter().any(|name| name == "Bean");
    let modifier = |word: &str| tokens.iter().any(|token| token == word);
    let overriding = !modifier("private") && !modifier("static");
    let overridable = overriding && !modifier("final");
    if !is_ident(&name)
        || name == "if"
        || name == "for"
        || name == "while"
        || name == "switch"
        || name == "catch"
        || return_type == "new"
    {
        restore(cursor, saved);
        return None;
    }
    let name_range = Range::new(shift_back(name_end, &name), name_end);
    cursor.skip_gap();
    if !cursor.rest().starts_with('(') {
        restore(cursor, saved);
        return None;
    }
    let params_text = read_balanced(cursor)?;
    let parameter_erasures = parameter_erasures(&params_text);
    let params = parameter_erasures.len();
    let declared = |cursor: &Cursor| MethodDecl {
        name: name.clone(),
        name_range,
        parameters: params,
        parameter_text: params_text.clone(),
        parameter_erasures: parameter_erasures.clone(),
        type_parameters: type_parameters.clone(),
        type_bounds: type_bounds.clone(),
        annotations: annotations.clone(),
        bean,
        return_type: return_type.clone(),
        overriding,
        overridable,
        range: Range::new(start, cursor.position()),
    };
    cursor.skip_gap();
    if cursor.rest().starts_with(',') {
        // 参数列表后是逗号的不是方法声明，比如枚举常量 NAME(...)。
        // 此时若继续往下走"逐字扫描到方法体"的分支，会一路扫到常量区末尾
        // 的分号再整体回退，外层循环又逐字符重试，枚举常量区因此平方级重复解析。
        restore(cursor, saved);
        return None;
    }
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
        while !cursor.rest().is_empty()
            && !cursor.rest().starts_with('{')
            && !cursor.rest().starts_with(';')
        {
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
        if tokens.len() < 2 {
            // 构造函数或匿名类：方法体已消费，但不作为可重写方法索引。
            return None;
        }
        return Some(declared(cursor));
    }
    restore(cursor, saved);
    None
}

fn scan_call(cursor: &mut Cursor, calls: &mut Vec<Call>) -> bool {
    let saved = snapshot(cursor);
    let mut parts = Vec::new();
    let mut name_end = cursor.position();
    loop {
        cursor.skip_gap();
        if !cursor
            .rest()
            .starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        {
            break;
        }
        let word = read_ident(cursor);
        name_end = cursor.position();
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
    let name_range = Range::new(shift_back(name_end, &name), name_end);
    let arguments_start = snapshot(cursor);
    let Some(params_text) = read_balanced(cursor) else {
        restore(cursor, saved);
        return false;
    };
    let parameters = count_arguments(&params_text);
    calls.push(Call {
        name,
        name_range,
        parameters,
        receiver,
    });
    // The method-body scanner must also visit calls inside these arguments.
    // Advance past the opening parenthesis, not the entire argument list.
    restore(cursor, arguments_start);
    cursor.bump();
    true
}

fn call_being_typed(text: &str, at: Position) -> Option<Call> {
    let byte = openidea_plugin::text::offset(text, at)?;
    let before = &text[..byte];
    let part = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == ' ';
    let start = before.rfind(|c: char| !part(c))?;
    let fragment = before[start..]
        .trim_start_matches(|c: char| !part(c))
        .trim();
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
    let mut cursor = Cursor::new(header);
    while !cursor.rest().is_empty() {
        cursor.skip_gap();
        if cursor.rest().starts_with('@') && !cursor.rest().starts_with("@interface") {
            cursor.bump();
            read_dotted(&mut cursor);
            skip_balanced(&mut cursor);
            continue;
        }
        let start = cursor.byte;
        let word = read_ident(&mut cursor);
        if matches!(word.as_str(), "class" | "interface" | "record" | "enum") {
            return Some(&header[start..]);
        }
        if cursor.byte == start {
            cursor.bump();
        }
    }
    None
}

fn type_header(header: &str) -> Option<(TypeKind, usize)> {
    let after_keyword = after_type_keyword(header)?;
    let mut cursor = Cursor::new(after_keyword);
    let keyword = read_ident(&mut cursor);
    let kind = if keyword == "interface" {
        TypeKind::Interface
    } else {
        TypeKind::Class
    };
    cursor.skip_gap();
    let name_at = header.len() - after_keyword.len() + cursor.byte;
    let name = read_ident(&mut cursor);
    (!name.is_empty()).then_some((kind, name_at))
}

fn name_from_header(header: &str) -> Option<String> {
    let (_, at) = type_header(header)?;
    let name = header[at..]
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()?;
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
            let word: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            rest = &rest[word.len()..];
            if word == "extends" || word == "implements" {
                specs.extend(parent_clause(&clause));
                clause.clear();
                in_clause = true;
            } else if word == "permits"
                && !clause.trim_end().ends_with('.')
                && !rest.trim_start().starts_with('.')
            {
                break;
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
            is_ident(name.rsplit('.').next()?).then(|| Parent {
                name: name.to_owned(),
                arguments,
            })
        })
        .collect()
}

/// `<String, java.util.List<Integer>>` 里每个类型实参的擦除类型，按位置一一对应，包名保留。
/// 通配符解析不出类型，记为空串占位。
fn type_argument_names(arguments: &str) -> Vec<String> {
    let Some(inner) = arguments.strip_prefix('<').and_then(angle_inner) else {
        return Vec::new();
    };
    split_args(inner)
        .iter()
        .map(|argument| argument_erasure(argument))
        .collect()
}

/// 类型实参的擦除类型：`java.util.List<String>` 变成 `java.util.List`，`String[]` 保留数组后缀，
/// `? extends X` 得到空串。
fn argument_erasure(argument: &str) -> String {
    let text = without_type_arguments(argument.trim_start());
    let len = text
        .chars()
        .take_while(|c| {
            c.is_ascii_alphanumeric() || *c == '_' || *c == '.' || *c == '[' || *c == ']'
        })
        .map(char::len_utf8)
        .sum();
    text[..len].to_owned()
}

/// 类型声明的类型参数名：`class Base<T, U extends Comparable<U>>` 得到 `T`、`U`。
fn type_parameters_of(after_keyword: &str) -> Vec<String> {
    let Some(arguments) = after_type_name(after_keyword).strip_prefix('<') else {
        return Vec::new();
    };
    let Some(inner) = angle_inner(arguments) else {
        return Vec::new();
    };
    split_args(inner)
        .iter()
        .filter_map(|parameter| leading_identifier(parameter))
        .map(str::to_owned)
        .collect()
}

/// `after_keyword` 里类型名之后的部分。
fn after_type_name(after_keyword: &str) -> &str {
    let keyword_len = after_keyword
        .split_whitespace()
        .next()
        .map_or(0, |word| word.len());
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
    let len = text
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '.')
        .map(char::len_utf8)
        .sum();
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

fn read_until_brace(cursor: &mut Cursor) -> Option<String> {
    let start = cursor.byte;
    let mut parentheses = 0usize;
    while !cursor.rest().is_empty() {
        cursor.skip_gap();
        if parentheses == 0 && cursor.rest().starts_with('{') {
            break;
        }
        match cursor.bump() {
            Some('(') => parentheses += 1,
            Some(')') => parentheses = parentheses.saturating_sub(1),
            _ => {}
        }
    }
    if !cursor.rest().starts_with('{') {
        return None;
    }
    let header = cursor.text[start..cursor.byte].to_owned();
    cursor.bump();
    Some(header)
}

fn count_arguments(text: &str) -> usize {
    let inner = text.trim().strip_prefix('(').unwrap_or(text);
    let inner = inner.strip_suffix(')').unwrap_or(inner);
    split_list(&without_comments(inner), true).len()
}

fn read_balanced(cursor: &mut Cursor) -> Option<String> {
    if !cursor.rest().starts_with('(') {
        return None;
    }
    let start = cursor.byte;
    let mut depth = 0i32;
    while !cursor.rest().is_empty() {
        cursor.skip_gap();
        match cursor.bump() {
            Some('(') => depth += 1,
            Some(')') => {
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
    let plain = without_annotations(&without_comments(&parameter_text.replace("...", "[]")));
    let inner = plain.trim().trim_start_matches('(').trim_end_matches(')');
    split_args(inner)
        .iter()
        .filter_map(|part| parameter_parts(part))
        .find_map(|(kind, ident)| (ident == name).then_some(kind))
}

fn field_type(model: &FileModel, at: Position, name: &str) -> Option<String> {
    let ty = model.types.iter().find(|ty| contains(ty.range, at))?;
    ty.fields
        .iter()
        .find(|field| field.name == name)
        .map(|field| field.type_name.clone())
}

fn split_args(text: &str) -> Vec<String> {
    split_list(text, false)
}

fn split_list(text: &str, expressions: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = Cursor::new(text);
    let mut start = 0;
    let (mut round, mut square, mut brace, mut angle) = (0usize, 0usize, 0usize, 0usize);
    while !cursor.rest().is_empty() {
        cursor.skip_gap();
        let at = cursor.byte;
        match cursor.bump() {
            Some('(') => round += 1,
            Some(')') => round = round.saturating_sub(1),
            Some('[') => square += 1,
            Some(']') => square = square.saturating_sub(1),
            Some('{') => brace += 1,
            Some('}') => brace = brace.saturating_sub(1),
            Some('<') if angle > 0 || !expressions || expression_type_arguments(text, at) => {
                angle += 1
            }
            Some('>') => angle = angle.saturating_sub(1),
            Some(',') if round + square + brace + angle == 0 => {
                out.push(text[start..at].trim().to_owned());
                start = cursor.byte;
            }
            _ => {}
        }
    }
    if !text[start..].trim().is_empty() {
        out.push(text[start..].trim().to_owned());
    }
    out
}

/// In expressions `<` can be a comparison. Only construction, casts,
/// `instanceof` and explicit method type arguments introduce generic syntax.
fn expression_type_arguments(text: &str, at: usize) -> bool {
    let Some(inner) = angle_inner(&text[at + 1..]) else {
        return false;
    };
    if inner.contains(['(', ')', '{', '}']) {
        return false;
    }
    let before = text[..at].trim_end();
    if before.ends_with('.') {
        return true;
    }
    let name_start = before
        .rfind(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '.')
        .map_or(0, |i| i + 1);
    let prefix = before[..name_start].trim_end();
    prefix.ends_with("new") || prefix.ends_with("instanceof") || prefix.ends_with('(')
}

fn read_dotted(cursor: &mut Cursor) -> String {
    let mut out = String::new();
    loop {
        cursor.skip_gap();
        if cursor
            .rest()
            .starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        {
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
    while cursor
        .rest()
        .starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
    {
        out.push(cursor.bump().unwrap());
    }
    out
}

/// 读一个带类型实参和数组后缀的类型，连同标识符结束的位置一起返回。
/// 修饰符后面的 `<T>` 是方法自己的类型参数，不属于这个 token，作为第三项交出来。
fn read_type_token(cursor: &mut Cursor) -> Option<(String, Position, Option<String>)> {
    cursor.skip_gap();
    if !cursor
        .rest()
        .starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
    {
        return None;
    }
    let mut token = read_ident(cursor);
    let mut end = cursor.position();
    let mut dropped = None;
    loop {
        cursor.skip_gap();
        if cursor.rest().starts_with('<') {
            let arguments = read_type_arguments(cursor)?;
            if MODIFIERS.contains(&token.as_str()) {
                dropped = Some(arguments);
            } else {
                token.push_str(&arguments);
            }
        }
        cursor.skip_gap();
        if !cursor.rest().starts_with('.') {
            break;
        }
        cursor.bump();
        cursor.skip_gap();
        if !cursor
            .rest()
            .starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        {
            return None;
        }
        token.push('.');
        token.push_str(&read_ident(cursor));
        end = cursor.position();
    }
    while cursor.rest().starts_with('[') {
        token.push_str("[]");
        cursor.bump();
        cursor.skip_gap();
        if cursor.rest().starts_with(']') {
            cursor.bump();
            cursor.skip_gap();
        }
    }
    Some((token, end, dropped))
}

/// `<T, R extends Comparable<R>>` 里的类型参数名。
fn type_names(type_parameters: &str) -> Vec<String> {
    let Some(inner) = type_parameters.strip_prefix('<').and_then(angle_inner) else {
        return Vec::new();
    };
    split_args(inner)
        .iter()
        .filter_map(|parameter| leading_identifier(parameter))
        .map(str::to_owned)
        .collect()
}

/// 方法类型变量的首个上界，交叉界只取第一项；泛型上界去掉类型实参。
fn method_type_bounds(type_parameters: &str) -> Vec<String> {
    let Some(inner) = type_parameters.strip_prefix('<').and_then(angle_inner) else {
        return Vec::new();
    };
    split_args(inner)
        .iter()
        .map(|parameter| {
            let mut cursor = Cursor::new(parameter);
            read_ident(&mut cursor);
            cursor.skip_gap();
            if read_ident(&mut cursor) == "extends" {
                if let Some((bound, _, _)) = read_type_token(&mut cursor) {
                    return without_type_arguments(&bound);
                }
            }
            "java.lang.Object".to_owned()
        })
        .collect()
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

/// 形参的擦除类型：去掉注解、注释和参数名，可变参数按数组算，泛型实参去掉，包名保留。
fn parameter_erasures(parameter_text: &str) -> Vec<String> {
    let plain = without_annotations(&without_comments(&parameter_text.replace("...", "[]")));
    let inner = plain.trim().trim_start_matches('(').trim_end_matches(')');
    split_args(inner)
        .iter()
        .map(|part| parameter_kind(part))
        .collect()
}

/// `plain` 是去掉注解和注释以后的一个参数：`String name`，或者只有类型的 `String`。
fn parameter_kind(plain: &str) -> String {
    parameter_parts(plain).map_or_else(String::new, |(kind, _)| kind)
}

/// Shared declaration parser for overload keys and receiver lookup.
fn parameter_parts(plain: &str) -> Option<(String, String)> {
    let mut cursor = Cursor::new(plain);
    let (mut kind, _, _) = read_type_token(&mut cursor)?;
    if kind == "final" {
        kind = read_type_token(&mut cursor)?.0;
    }
    let kind = without_type_arguments(&kind);
    if cursor.rest().is_empty() {
        return Some((kind, String::new()));
    }
    let (name, _, _) = read_type_token(&mut cursor)?;
    let ident = name.trim_end_matches("[]");
    is_ident(ident).then(|| (format!("{kind}{}", &name[ident.len()..]), ident.to_owned()))
}

/// 方法在重写关系里的成员名：`名字(规范参数类型,…)`。
fn member(name: &str, types: &[String]) -> String {
    format!("{name}({})", types.join(","))
}

/// 方法的规范参数类型（主 key 使用第一个候选）。声明类型自己的和方法自己的类型变量都保持原名。
fn canonical_parameters(
    model: &FileModel,
    type_parameters: &[String],
    method: &MethodDecl,
    same_package: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    parameter_candidate_lists(model, type_parameters, method, same_package)
        .into_iter()
        .filter_map(|mut candidates| (!candidates.is_empty()).then(|| candidates.remove(0)))
        .collect()
}

/// 每个参数的候选规范类型。单类型导入和本文件声明是确定的；有按需导入时，java.lang、按需导入
/// 和同包都可能是真实类型，全部列出交给宿主用父类实际发布的 key 去匹配。
fn parameter_candidate_lists(
    model: &FileModel,
    type_parameters: &[String],
    method: &MethodDecl,
    same_package: &dyn Fn(&str) -> bool,
) -> Vec<Vec<String>> {
    let mut variables = type_parameters.to_vec();
    variables.extend(method.type_parameters.iter().cloned());
    method
        .parameter_erasures
        .iter()
        .map(|erasure| type_candidates(model, &variables, erasure, same_package))
        .collect()
}

/// 参数类型的候选规范名，按优先级排列。
fn type_candidates(
    model: &FileModel,
    type_variables: &[String],
    erasure: &str,
    same_package: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let base = erasure.trim_end_matches("[]");
    let suffix = &erasure[base.len()..];
    let with_suffix = |name: String| format!("{name}{suffix}");
    if base.contains('.') {
        let resolved = resolve_dotted(model, base).unwrap_or_else(|| base.to_owned());
        return vec![with_suffix(resolved)];
    }
    if JAVA_LANG.contains(&base) {
        // java.lang 的类型优先于任何按需导入，且唯一。
        return vec![with_suffix(format!("java.lang.{base}"))];
    }
    if erasure.is_empty()
        || type_variables.iter().any(|variable| variable == base)
        || is_primitive(base)
    {
        // 保留数组后缀：T[] 的类型变量位置是 $0[]，不是 $0。
        return vec![erasure.to_owned()];
    }
    if let Some((_, qualified)) = model.imports.iter().find(|(simple, _)| simple == base) {
        return vec![with_suffix(qualified.clone())];
    }
    if model.types.iter().any(|ty| ty.name == base) {
        return vec![with_suffix(qualify(&model.package, base))];
    }
    if model.on_demand.is_empty() {
        let resolved = if JAVA_LANG.contains(&base) {
            format!("java.lang.{base}")
        } else {
            qualify(&model.package, base)
        };
        return vec![with_suffix(resolved)];
    }
    // 顺序即优先级：java.lang、按需导入、同包兜底。主候选决定标记，全部候选都会发布定义，
    // 让不同文件的主候选能命中对方发布的候选定义，同时避免同一位置出现两个箭头。
    let mut out: Vec<String> = Vec::new();
    // 按需导入按包名排序，并用 JDK 类型表消除导入顺序依赖。
    let mut packages: Vec<&String> = model.on_demand.iter().collect();
    packages.sort();
    if let Some(package) = packages
        .iter()
        .find(|package| jdk_package(base) == Some(package.as_str()))
    {
        // 已知 JDK 类型只保留唯一候选，避免把不存在的包发布成关系键。
        out.push(with_suffix(qualify(package.as_str(), base)));
    } else if !packages.is_empty() {
        if same_package(base) {
            // 同包类型确实存在：按 Java 优先级只保留同包候选，避免把无关重载连成关系。
            out.push(with_suffix(qualify(&model.package, base)));
        } else {
            // 项目类型：非 JDK 包优先，所有按需导入都是候选。
            packages.sort_by_key(|package| {
                JDK_TYPES.iter().any(|(jdk, _)| *jdk == package.as_str())
            });
            for package in packages {
                out.push(with_suffix(qualify(package.as_str(), base)));
            }
            out.push(with_suffix(qualify(&model.package, base)));
        }
    } else {
        out.push(with_suffix(qualify(&model.package, base)));
    }
    out.dedup();
    out
}

/// 参数候选类型的笛卡尔积，最多 16 个成员名。
fn member_candidates(name: &str, candidates: &[Vec<String>]) -> Vec<String> {
    let mut combos: Vec<Vec<String>> = vec![Vec::new()];
    for options in candidates {
        let mut next = Vec::new();
        for combo in &combos {
            for option in options {
                let mut extended = combo.clone();
                extended.push(option.clone());
                next.push(extended);
            }
        }
        combos = next;
        if combos.len() > 16 {
            return Vec::new();
        }
    }
    let mut out: Vec<String> = combos
        .iter()
        .map(|types| member(name, types))
        .collect();
    out.dedup();
    out
}

/// 只擦除方法自己的类型变量，类的类型变量仍由父类实参的有序替换处理。
fn erased_method_parameters(
    model: &FileModel,
    class_variables: &[String],
    method: &MethodDecl,
    types: &[String],
) -> Vec<String> {
    types
        .iter()
        .map(|kind| {
            let base = kind.trim_end_matches("[]");
            let suffix = &kind[base.len()..];
            let mut bound = base.to_owned();
            // 类型变量可以把另一个变量作为上界；限次追踪，损坏源码里的循环界不会卡住索引。
            for _ in 0..method.type_parameters.len() {
                let Some(i) = method
                    .type_parameters
                    .iter()
                    .position(|variable| variable == &bound)
                else {
                    break;
                };
                bound = method.type_bounds[i].clone();
            }
            if method.type_parameters.contains(&bound) {
                bound = "java.lang.Object".to_owned();
            }
            format!("{}{suffix}", canonical_type(model, class_variables, &bound))
        })
        .collect()
}

/// 声明类型一侧按序号记类型变量的成员名：类的第 i 个类型变量记作 `$i`，方法自己的第 i 个记作 `#i`，
/// 其余参数保留规范类型，数组后缀保留。方法自己声明了同名类型变量时，它遮住了类的类型变量。
/// 没有参数落在类型变量上时返回 `None`。
fn declared_positional(
    name: &str,
    types: &[String],
    class_variables: &[String],
    method_variables: &[String],
) -> Option<String> {
    let mut replaced = false;
    let out: Vec<String> = types
        .iter()
        .map(|t| {
            let base = t.trim_end_matches("[]");
            let index = |variables: &[String]| variables.iter().position(|v| v == base);
            let slot = match index(method_variables) {
                Some(i) => Some(format!("#{i}")),
                None => index(class_variables).map(|i| format!("${i}")),
            };
            match slot {
                Some(slot) => {
                    replaced = true;
                    format!("{slot}{}", &t[base.len()..])
                }
                None => t.clone(),
            }
        })
        .collect();
    replaced.then(|| member(name, &out))
}

/// 重写方法一侧按序号记类型变量的候选成员名。`class_variables` 是子类自己的类型变量，`arguments` 是
/// 父类的类型实参，第 j 个实参对应父类的第 j 个类型变量。
/// 参数是方法自己的类型变量时记作 `#i`；是子类的类型变量时，它必然作为某个实参传给了父类，记作 `$j`；
/// 是具体类型时，它可能对应父类的类型变量（等于某个实参），也可能对应父类的具体参数，两种都列出来，
/// 由父类实际声明的 key 去匹配。几个实参是同一个类型时，每个位置都有多种可能，全部列出。
/// 没有参数落在类型变量上时返回空。
fn substituted_members(
    name: &str,
    types: &[String],
    class_variables: &[String],
    method_variables: &[String],
    arguments: &[String],
) -> Vec<String> {
    let mut choices: Vec<Vec<String>> = Vec::new();
    let mut replaced = false;
    for t in types {
        let base = t.trim_end_matches("[]");
        let suffix = &t[base.len()..];
        let slots: Vec<(usize, &str)> = arguments
            .iter()
            .enumerate()
            .filter_map(|(j, argument)| {
                if argument.is_empty() {
                    return None;
                }
                let suffix = t.strip_prefix(argument.as_str())?;
                suffix
                    .trim_start_matches("[]")
                    .is_empty()
                    .then_some((j, suffix))
            })
            .collect();
        if let Some(i) = method_variables.iter().position(|v| v == base) {
            replaced = true;
            choices.push(vec![format!("#{i}{suffix}")]);
        } else if class_variables.iter().any(|v| v == base) {
            // 子类的类型变量没有传给这个父类，这个方法就不可能是对它某个泛型方法的重写。
            if slots.is_empty() {
                return Vec::new();
            }
            replaced = true;
            choices.push(
                slots
                    .iter()
                    .map(|(j, suffix)| format!("${j}{suffix}"))
                    .collect(),
            );
        } else if slots.is_empty() {
            choices.push(vec![t.clone()]);
        } else {
            replaced = true;
            let mut options: Vec<String> = slots
                .iter()
                .map(|(j, suffix)| format!("${j}{suffix}"))
                .collect();
            options.push(t.clone());
            choices.push(options);
        }
    }
    if !replaced {
        return Vec::new();
    }
    let mut combos = vec![String::new()];
    for options in choices {
        let mut next = Vec::new();
        for combo in &combos {
            for option in &options {
                next.push(format!(
                    "{combo}{}{option}",
                    if combo.is_empty() { "" } else { "," }
                ));
            }
        }
        combos = next;
        if combos.len() > 16 {
            return Vec::new();
        }
    }
    combos
        .into_iter()
        .map(|combo| format!("{name}({combo})"))
        .collect()
}

/// 去掉注解。注解的参数可能带括号和空格，不能进入签名。
fn without_annotations(text: &str) -> String {
    let mut cursor = Cursor::new(text);
    let mut out = String::new();
    while !cursor.rest().is_empty() {
        if cursor.rest().starts_with('@') {
            cursor.bump();
            read_dotted(&mut cursor);
            skip_balanced(&mut cursor);
            out.push(' ');
        } else {
            out.push(cursor.bump().unwrap());
        }
    }
    out
}

/// 去掉 `//` 和 `/* */` 注释，注释里的逗号会把参数拆错。
fn without_comments(text: &str) -> String {
    let mut out = String::new();
    let mut cursor = Cursor::new(text);
    while !cursor.rest().is_empty() {
        if cursor.rest().starts_with("//") {
            while let Some(ch) = cursor.bump() {
                if ch == '\n' {
                    break;
                }
            }
            out.push(' ');
        } else if cursor.rest().starts_with("/*") {
            cursor.bump();
            cursor.bump();
            while !cursor.rest().is_empty() && !cursor.rest().starts_with("*/") {
                cursor.bump();
            }
            cursor.bump();
            cursor.bump();
            out.push(' ');
        } else if cursor.rest().starts_with('"') || cursor.rest().starts_with('\'') {
            let start = cursor.byte;
            cursor.skip_literal();
            out.push_str(&text[start..cursor.byte]);
        } else {
            out.push(cursor.bump().unwrap());
        }
    }
    out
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
    let _ = read_balanced(cursor);
}

fn word_range(cursor: &mut Cursor) -> Range {
    let start = cursor.position();
    read_ident(cursor);
    Range::new(start, cursor.position())
}

fn shift_back(at: Position, word: &str) -> Position {
    Position::new(
        at.line,
        at.character
            .saturating_sub(word.encode_utf16().count() as u32),
    )
}

fn is_ident(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {
            chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        _ => false,
    }
}

struct Snap {
    byte: usize,
    line: u32,
    character: u32,
}

fn snapshot(cursor: &Cursor) -> Snap {
    Snap {
        byte: cursor.byte,
        line: cursor.line,
        character: cursor.character,
    }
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
        let edges = Hierarchy.index(&IndexDocument {
            path: path.into(),
            text: text.into(),
            symbols: Vec::new(),
        });
        (path.to_owned(), text.to_owned(), edges)
    }

    /// `path` 文件里覆盖 `word` 的 anchor 的 key，`anchors` 选中定义、引用或 marker。
    fn keys_at(
        files: &[(String, String, Edges)],
        path: &str,
        word: &str,
        anchors: fn(&Edges) -> &[Anchor],
    ) -> Vec<String> {
        let (_, text, edges) = files.iter().find(|(file, _, _)| file == path).unwrap();
        anchors(edges)
            .iter()
            .filter(|anchor| range_text(text, anchor.range) == word)
            .map(|anchor| anchor.key.clone())
            .collect()
    }

    /// `path` 文件里从 `line` 行开始的 anchor 的 key。
    fn keys_on(
        files: &[(String, String, Edges)],
        path: &str,
        line: u32,
        anchors: fn(&Edges) -> &[Anchor],
    ) -> Vec<String> {
        let (_, _, edges) = files.iter().find(|(file, _, _)| file == path).unwrap();
        anchors(edges)
            .iter()
            .filter(|anchor| anchor.range.start.line == line)
            .map(|anchor| anchor.key.clone())
            .collect()
    }

    /// `path` 文件里覆盖 `word`、能解析到目标的 marker。
    fn resolvable_markers(
        files: &[(String, String, Edges)],
        path: &str,
        word: &str,
    ) -> Vec<String> {
        let (_, text, edges) = files.iter().find(|(file, _, _)| file == path).unwrap();
        edges
            .markers
            .iter()
            .filter(|anchor| {
                range_text(text, anchor.range) == word
                    && !targets(files, path, &anchor.key).is_empty()
            })
            .map(|anchor| anchor.key.clone())
            .collect()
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
                    found.push(format!(
                        "{file}:{}:{}",
                        anchor.range.start.line, anchor.range.start.character
                    ));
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
        assert_eq!(
            range_text(text, model.types[0].methods[0].name_range),
            "run"
        );
    }

    #[test]
    fn arrows_and_call_sites_resolve_through_the_index() {
        let base = "package a;\ninterface Base {\n  void run();\n}\n";
        let child = "package a;\nclass Child implements Base {\n  public void run() {}\n}\n";
        let demo = "package a;\nclass Demo {\n  void go(Base base) { base.run(); }\n}\n";
        let files = [
            index("Base.java", base),
            index("Child.java", child),
            index("Demo.java", demo),
        ];

        assert_eq!(
            keys_at(&files, "Child.java", "run", |edges| &edges.markers),
            ["all.a.Child#run()", "super.a.Base#run()"]
        );
        assert_eq!(
            targets(&files, "Child.java", "super.a.Base#run()"),
            [where_is("Base.java", base, "run")]
        );

        assert_eq!(
            keys_at(&files, "Base.java", "run", |edges| &edges.markers),
            ["all.a.Base#run()"]
        );
        assert_eq!(
            marker_targets(&files, "Base.java", "run"),
            [where_is("Child.java", child, "run")]
        );

        assert_eq!(
            reference_targets(&files, "Demo.java", "run"),
            [where_is("Base.java", base, "run")]
        );
    }

    #[test]
    fn every_implementation_is_a_target_of_the_down_arrow() {
        let base = "package a;\ninterface Base {\n  void run();\n}\n";
        let one = "package a;\nclass One implements Base {\n  public void run() {}\n}\n";
        let two = "package a;\nclass Two implements Base {\n  public void run() {}\n}\n";
        let files = [
            index("Base.java", base),
            index("One.java", one),
            index("Two.java", two),
        ];
        assert_eq!(
            marker_targets(&files, "Base.java", "run"),
            [
                where_is("One.java", one, "run"),
                where_is("Two.java", two, "run")
            ]
        );
    }

    #[test]
    fn an_indirect_implementation_is_a_target_of_the_down_arrow() {
        let root = "package a;\nabstract class Root {\n  abstract void run();\n}\n";
        let base = "package a;\nabstract class Base extends Root {\n}\n";
        let child = "package a;\nclass Child extends Base {\n  public void run() {}\n}\n";
        let files = [
            index("Root.java", root),
            index("Base.java", base),
            index("Child.java", child),
        ];
        assert_eq!(
            marker_targets(&files, "Root.java", "run"),
            [where_is("Child.java", child, "run")]
        );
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
        let child =
            "package a;\nimport b.Base;\nclass Child extends Base {\n  public void run() {}\n}\n";
        let files = [
            index(
                "a/Base.java",
                "package a;\nclass Base {\n  void run() {}\n}\n",
            ),
            index("b/Base.java", other),
            index("a/Child.java", child),
        ];
        assert_eq!(
            keys_at(&files, "a/Child.java", "run", |edges| &edges.markers),
            ["all.a.Child#run()", "super.b.Base#run()"]
        );
        assert_eq!(
            targets(&files, "a/Child.java", "super.b.Base#run()"),
            [where_is("b/Base.java", other, "run")]
        );
    }

    #[test]
    fn bean_marker_reaches_every_definition() {
        let service = "package a;\n@Service\nclass UserService {\n}\n";
        let config =
            "package a;\nclass Config {\n  @Bean\n  UserService users() { return null; }\n}\n";
        let demo = "package a;\nclass Demo {\n  @Autowired\n  UserService users;\n}\n";
        let files = [
            index("UserService.java", service),
            index("Config.java", config),
            index("Demo.java", demo),
        ];
        let expected = [
            where_is("Config.java", config, "users"),
            where_is("UserService.java", service, "UserService"),
        ];
        assert_eq!(marker_targets(&files, "Demo.java", "users"), expected);
    }

    #[test]
    fn a_same_named_class_in_another_package_is_not_the_bean_target() {
        let service = "package a;\n@Service\nclass UserService {\n}\n";
        let plain = "package b;\nclass UserService {\n}\n";
        let demo = "package b;\nclass Demo {\n  @Autowired\n  UserService users;\n}\n";
        let files = [
            index("a/UserService.java", service),
            index("b/UserService.java", plain),
            index("b/Demo.java", demo),
        ];
        assert_eq!(
            marker_targets(&files, "b/Demo.java", "users"),
            [where_is("b/UserService.java", plain, "UserService")]
        );
    }

    #[test]
    fn bean_targets_do_not_tie_a_field_name_to_other_names() {
        // 注入字段只发布 marker，落在别的声明上的 Bean 目标范围是空的。
        // 这两类 anchor 都不会成为重命名的范围，改字段名不会连带改类名，反之也不会。
        let api = "package a;\ninterface UserService {\n}\n";
        let impl_ = "package a;\n@Service\nclass UserServiceImpl implements UserService {\n}\n";
        let config =
            "package a;\nclass Config {\n  @Bean\n  UserService users() { return null; }\n}\n";
        let demo = "package a;\nclass Demo {\n  @Autowired\n  UserService users;\n}\n";
        let files = [
            index("UserService.java", api),
            index("UserServiceImpl.java", impl_),
            index("Config.java", config),
            index("Demo.java", demo),
        ];
        assert!(files[3].2.references.is_empty());
        for (_, _, edges) in &files {
            for anchor in edges
                .definitions
                .iter()
                .filter(|anchor| anchor.key.starts_with("bean."))
            {
                // 唯一的例外是带注解的类自己的定义：它落在自己的名字上，key 也只属于它自己。
                if anchor.key == "bean.a.UserServiceImpl#bean" {
                    assert_ne!(anchor.range.start, anchor.range.end);
                    continue;
                }
                assert_eq!(anchor.range.start, anchor.range.end, "{}", anchor.key);
            }
            for anchor in edges
                .definitions
                .iter()
                .filter(|anchor| anchor.key.starts_with("type."))
            {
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
        let files = [
            index("UserService.java", api),
            index("UserServiceImpl.java", impl_),
            index("Demo.java", demo),
        ];
        assert_eq!(
            marker_targets(&files, "Demo.java", "users"),
            [where_is("UserServiceImpl.java", impl_, "UserServiceImpl")]
        );
    }

    #[test]
    fn an_implementation_behind_an_abstract_class_is_still_found() {
        let api = "package a;\ninterface UserService {\n}\n";
        let base = "package a;\nabstract class BaseUserService implements UserService {\n}\n";
        let impl_ = "package a;\n@Service\nclass UserServiceImpl extends BaseUserService {\n}\n";
        let demo = "package a;\nclass Demo {\n  @Autowired\n  UserService users;\n}\n";
        let files = [
            index("UserService.java", api),
            index("BaseUserService.java", base),
            index("UserServiceImpl.java", impl_),
            index("Demo.java", demo),
        ];
        let expected = [
            where_is("UserService.java", api, "UserService"),
            where_is("UserServiceImpl.java", impl_, "UserServiceImpl"),
        ];
        assert_eq!(marker_targets(&files, "Demo.java", "users"), expected);
    }

    #[test]
    fn a_declaration_with_a_throws_clause_gets_both_arrows() {
        let api = "package a;\ninterface TasksService {\n  TaskVO query() throws Exception;\n}\n";
        let impl_ = "package a;\nclass TasksServiceImpl implements TasksService {\n  public TaskVO query() throws Exception { return null; }\n}\n";
        let files = [
            index("TasksService.java", api),
            index("TasksServiceImpl.java", impl_),
        ];
        assert_eq!(
            marker_targets(&files, "TasksService.java", "query"),
            [where_is("TasksServiceImpl.java", impl_, "query")]
        );
        assert_eq!(
            keys_at(&files, "TasksServiceImpl.java", "query", |edges| &edges
                .markers),
            [
                "all.a.TasksServiceImpl#query()",
                "super.a.TasksService#query()"
            ]
        );
        assert_eq!(
            targets(
                &files,
                "TasksServiceImpl.java",
                "super.a.TasksService#query()"
            ),
            [where_is("TasksService.java", api, "query")]
        );
    }

    #[test]
    fn enum_methods_are_indexed() {
        let text = "package a;\nenum YesNo {\n    YES(\"1\"),\n    NO(\"0\");\n\n    private String code;\n\n    public String getCode() {\n        return code;\n    }\n}\n";
        let demo =
            "package a;\nclass Demo {\n  void go(YesNo yesNo) {\n    yesNo.getCode();\n  }\n}\n";
        let files = [index("YesNo.java", text), index("Demo.java", demo)];
        assert_eq!(
            reference_targets(&files, "Demo.java", "getCode"),
            [where_is("YesNo.java", text, "getCode")]
        );
        // 带参数的枚举常量不是方法。
        assert!(
            !files[0]
                .2
                .definitions
                .iter()
                .any(|anchor| anchor.key.contains("#NO/") || anchor.key.contains("#YES/"))
        );
    }

    #[test]
    fn type_arguments_are_not_parents() {
        let text = "package a;\nimport b.Base;\nclass Child<T extends Runnable> extends Base<Tasks, Long> {\n  public void run() {}\n}\n";
        let (_, _, edges) = index("Child.java", text);
        let up: Vec<&str> = edges
            .markers
            .iter()
            .filter(|anchor| anchor.key.starts_with("super."))
            .map(|anchor| anchor.key.as_str())
            .collect();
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
                location: Location {
                    path: "/project/src/User.java".into(),
                    range: Range::default(),
                },
            }],
        );
        host.on_search(|_, _| panic!("补全不能搜索整个项目"));
        let text = "package a;\nclass Demo {\n  void go() { User.sa }\n}\n";
        let at =
            openidea_plugin::text::position(text, text.find("User.sa").unwrap() + "User.sa".len());
        let doc = Document {
            path: "/project/src/Demo.java".into(),
            language: "java".into(),
            version: 1,
            text: text.into(),
        };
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
        let keys: Vec<&str> = edges
            .references
            .iter()
            .map(|anchor| anchor.key.as_str())
            .collect();
        assert_eq!(
            keys,
            ["a.User#save/0", "a.UserService#save/0", "b.Order#find/0"]
        );
    }

    #[test]
    fn an_inherited_method_is_found_through_the_parents() {
        let base = "package a;\ninterface Base {\n  void run();\n}\n";
        let child = "package a;\ninterface Child extends Base {\n}\n";
        let demo = "package a;\nclass Demo {\n  void go(Child child) { child.run(); }\n}\n";
        let files = [
            index("Base.java", base),
            index("Child.java", child),
            index("Demo.java", demo),
        ];
        assert_eq!(
            reference_targets(&files, "Demo.java", "run"),
            [where_is("Base.java", base, "run")]
        );
    }

    #[test]
    fn a_receiver_is_typed_by_the_parameters_of_its_own_method() {
        let text = "package a;\nclass Demo {\n  @Autowired\n  UserService user;\n  void save(User user) { user.getId(); }\n  void update(Order order) { user.getId(); }\n}\n";
        let (_, _, edges) = index("Demo.java", text);
        let keys: Vec<&str> = edges
            .references
            .iter()
            .map(|anchor| anchor.key.as_str())
            .collect();
        assert_eq!(keys, ["a.User#getId/0", "a.UserService#getId/0"]);
    }

    #[test]
    fn a_multibyte_character_before_the_receiver_does_not_panic() {
        let text = "class Demo { void go() { 用户.sa } }";
        let at =
            openidea_plugin::text::position(text, text.find("用户.sa").unwrap() + "用户.sa".len());
        assert!(call_being_typed(text, at).is_none());
    }

    #[test]
    fn methods_that_cannot_be_overridden_have_no_down_arrow() {
        let text = "package a;\nclass Demo extends Base {\n  Demo() {}\n  private void load() {}\n  static void main(String[] args) {}\n  public final void init() {}\n  void run() {}\n}\n";
        let (_, _, edges) = index("Demo.java", text);
        let lines = |prefix: &str| -> Vec<u32> {
            edges
                .markers
                .iter()
                .filter(|anchor| anchor.key.starts_with(prefix))
                .map(|anchor| anchor.range.start.line)
                .collect()
        };
        assert_eq!(lines("all."), [6]);
        assert_eq!(lines("super."), [5, 6]);
    }

    #[test]
    fn a_method_with_a_valued_annotation_is_indexed() {
        let text = "package a;\nclass Demo {\n  @GetMapping(\"/x\")\n  public void handle(Order order) { order.save(); }\n}\n";
        let (_, _, edges) = index("Demo.java", text);
        let declared: Vec<&str> = edges
            .definitions
            .iter()
            .map(|anchor| anchor.key.as_str())
            .filter(|key| key.starts_with("a.Demo#handle("))
            .collect();
        assert_eq!(declared, ["a.Demo#handle(a.Order)"]);
        assert!(
            edges
                .references
                .iter()
                .any(|anchor| anchor.key == "a.Order#save/0")
        );
    }

    #[test]
    fn a_generic_return_type_stays_in_the_index() {
        let base = "package a;\nimport java.util.List;\ninterface Base { List<String> find(); }\n";
        let child = "package a;\nimport java.util.List;\nclass Child implements Base {\n  public List<String> find() { return null; }\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        let (_, _, base_edges) = &files[0];
        assert!(
            base_edges
                .definitions
                .iter()
                .any(|anchor| anchor.key == "a.Base#find()")
        );
        assert!(
            base_edges
                .markers
                .iter()
                .any(|anchor| anchor.key.starts_with("all."))
        );
        assert_eq!(
            keys_at(&files, "Child.java", "find", |edges| &edges.markers),
            ["all.a.Child#find()", "super.a.Base#find()"]
        );
        assert_eq!(
            targets(&files, "Child.java", "super.a.Base#find()"),
            [where_is("Base.java", base, "find")]
        );
        assert_eq!(
            keys_at(&files, "Base.java", "find", |edges| &edges.markers),
            ["all.a.Base#find()"]
        );
        assert_eq!(
            marker_targets(&files, "Base.java", "find"),
            [where_is("Child.java", child, "find")]
        );
    }

    #[test]
    fn overloads_with_the_same_arity_do_not_share_a_key() {
        let base = "package a;\ninterface Base { void save(String s); }\n";
        let child = "package a;\nclass Child implements Base {\n  public void save(String s) {}\n  public void save(int n) {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        let supers = keys_at(&files, "Child.java", "save", |edges| &edges.markers);
        assert_eq!(
            supers,
            [
                "all.a.Child#save(java.lang.String)",
                "super.a.Base#save(java.lang.String)",
                "all.a.Child#save(int)",
                "super.a.Base#save(int)"
            ]
        );
        // 只有 save(java.lang.String) 是重写，save(int) 的向上箭头解析不到目标。
        assert_eq!(
            targets(&files, "Child.java", &supers[1]),
            [where_is("Base.java", base, "save")]
        );
        assert!(targets(&files, "Child.java", &supers[3]).is_empty());
        // 父类的向下箭头只指向 save(java.lang.String)。
        assert_eq!(
            keys_at(&files, "Base.java", "save", |edges| &edges.markers),
            ["all.a.Base#save(java.lang.String)"]
        );
        assert_eq!(
            marker_targets(&files, "Base.java", "save"),
            [where_is("Child.java", child, "save")]
        );
    }

    #[test]
    fn an_injected_field_with_an_initializer_anchors_its_name() {
        let text =
            "package a;\nclass Demo {\n  @Autowired\n  UserService service = factory.build();\n}\n";
        let model = parse_java(text);
        assert_eq!(
            range_text(text, model.types[0].fields[0].name_range),
            "service"
        );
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
        let text = format!(
            "package a;\nclass Child extends Base implements Runnable, java.io.Serializable {{\n{methods}}}\n"
        );
        let (_, _, edges) = index("Child.java", &text);
        for alias in &edges.aliases {
            assert!(
                alias.prefix.ends_with('#') && alias.target.ends_with('#'),
                "bad alias {} -> {}",
                alias.prefix,
                alias.target
            );
        }
        assert!(edges.aliases.len() <= 256, "{}", edges.aliases.len());
        for anchor in edges
            .definitions
            .iter()
            .chain(&edges.references)
            .chain(&edges.markers)
        {
            assert!(
                !anchor.key.is_empty() && anchor.key.len() <= 1024,
                "{}",
                anchor.key
            );
        }
        assert_eq!(
            parent_names(&parse_java(&text).types[0].parents),
            ["Base", "Runnable", "java.io.Serializable"]
        );
    }

    #[test]
    fn a_qualified_parent_name_is_resolved() {
        let base = "package b;\ninterface Base {\n  void run();\n}\n";
        let child = "package a;\nclass Child extends b.Base {\n  public void run() {}\n}\n";
        let files = [index("b/Base.java", base), index("a/Child.java", child)];
        assert_eq!(
            keys_at(&files, "a/Child.java", "run", |edges| &edges.markers),
            ["all.a.Child#run()", "super.b.Base#run()"]
        );
        assert_eq!(
            targets(&files, "a/Child.java", "super.b.Base#run()"),
            [where_is("b/Base.java", base, "run")]
        );
    }

    #[test]
    fn varargs_arrays_annotations_and_comments_do_not_change_the_signature() {
        let base = "package a;\ninterface Base {\n  void save(String... names);\n  void load(/* id */ @Size(max = 8) int id);\n  void take(String args[]);\n}\n";
        let child = "package a;\nclass Child implements Base {\n  public void save(String[] names) {}\n  public void load(@Size(max=8) final int id) {}\n  public void take(String[] args) {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        let save = keys_at(&files, "Child.java", "save", |edges| &edges.markers);
        assert_eq!(
            save,
            [
                "all.a.Child#save(java.lang.String[])",
                "super.a.Base#save(java.lang.String[])"
            ]
        );
        assert_eq!(
            targets(&files, "Child.java", &save[1]),
            [where_is("Base.java", base, "save")]
        );
        let load = keys_at(&files, "Child.java", "load", |edges| &edges.markers);
        assert_eq!(load, ["all.a.Child#load(int)", "super.a.Base#load(int)"]);
        assert_eq!(
            targets(&files, "Child.java", &load[1]),
            [where_is("Base.java", base, "load")]
        );
        // C 风格的数组参数 `String args[]` 和 `String[] args` 是同一个签名。
        let take = keys_at(&files, "Child.java", "take", |edges| &edges.markers);
        assert_eq!(
            take,
            [
                "all.a.Child#take(java.lang.String[])",
                "super.a.Base#take(java.lang.String[])"
            ]
        );
        assert_eq!(
            targets(&files, "Child.java", &take[1]),
            [where_is("Base.java", base, "take")]
        );
        assert_eq!(
            marker_targets(&files, "Base.java", "save"),
            [where_is("Child.java", child, "save")]
        );
        assert_eq!(
            marker_targets(&files, "Base.java", "load"),
            [where_is("Child.java", child, "load")]
        );
    }

    #[test]
    fn varargs_do_not_collide_with_a_method_without_parameters() {
        let text =
            "package a;\nclass Demo {\n  void save() {}\n  void save(String... names) {}\n}\n";
        let (_, _, edges) = index("Demo.java", text);
        let declared: Vec<&str> = edges
            .definitions
            .iter()
            .map(|anchor| anchor.key.as_str())
            .filter(|key| key.starts_with("a.Demo#save("))
            .collect();
        assert_eq!(
            declared,
            ["a.Demo#save()", "a.Demo#save(java.lang.String[])"]
        );
    }

    #[test]
    fn generic_static_private_and_final_methods_have_no_arrows() {
        let text = "package a;\nimport java.util.List;\nclass Demo extends Base {\n  static <T> List<T> of() { return null; }\n  private <T> T find(T id) { return null; }\n  public final <T> T build(T in) { return null; }\n  public <T> List<T> list() { return null; }\n}\n";
        let (_, _, edges) = index("Demo.java", text);
        let lines = |prefix: &str| -> Vec<u32> {
            edges
                .markers
                .iter()
                .filter(|anchor| anchor.key.starts_with(prefix))
                .map(|anchor| anchor.range.start.line)
                .collect()
        };
        // final 方法可以有向上箭头，只是不能被重写。它的参数是方法自己的类型变量，
        // 所以向上箭头有两个 key，一个按变量名，一个按序号。
        assert_eq!(lines("super."), [5, 5, 6]);
        assert_eq!(lines("all."), [6]);
    }

    #[test]
    fn a_generic_parent_method_links_to_its_concrete_override() {
        let base = "package a;\ninterface Base<T> {\n  void set(T value);\n}\n";
        let child = "package a;\nclass Child implements Base<String> {\n  public void set(String value) {}\n  public void set(Integer other) {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        // 父类把类型变量按序号记作 `$0`，子类按类型实参的位置对上它。精确的 key 和类型不在
        // 类型实参里的重载都解析不到，两边各只有一个能解析的箭头。
        let up = keys_at(&files, "Child.java", "set", |edges| &edges.markers);
        assert_eq!(
            up,
            [
                "all.a.Child#set(java.lang.String)",
                "super.a.Base#set(java.lang.String)",
                "super.a.Base#set($0)",
                "all.a.Child#set(java.lang.Integer)",
                "super.a.Base#set(java.lang.Integer)",
            ]
        );
        assert!(targets(&files, "Child.java", &up[1]).is_empty());
        assert_eq!(
            targets(&files, "Child.java", &up[2]),
            [where_is("Base.java", base, "set")]
        );
        assert!(targets(&files, "Child.java", &up[4]).is_empty());
        let down = keys_at(&files, "Base.java", "set", |edges| &edges.markers);
        assert_eq!(down, ["all.a.Base#set(T)", "all.a.Base#set($0)"]);
        assert!(targets(&files, "Base.java", &down[0]).is_empty());
        assert_eq!(
            targets(&files, "Base.java", &down[1]),
            [where_is("Child.java", child, "set")]
        );
    }

    #[test]
    fn a_generic_child_passes_its_type_variable_to_the_parent() {
        // 子类的类型变量名和父类的不同，按位置仍然对得上。
        let base = "package a;\ninterface Base<T> {\n  void set(T value);\n}\n";
        let child =
            "package a;\nclass Child<U> implements Base<U> {\n  public void set(U value) {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        // 子类自己的 `set(U)` 也是泛型方法，所以它作为父类一侧同样发布按序号记变量的向下箭头。
        // 按变量名匹配的精确 key 解析不到：父类不再让泛型方法的精确 key 参与关联。
        let keys = keys_at(&files, "Child.java", "set", |edges| &edges.markers);
        assert_eq!(
            keys,
            [
                "all.a.Child#set(U)",
                "all.a.Child#set($0)",
                "super.a.Base#set(U)",
                "super.a.Base#set($0)"
            ]
        );
        assert!(targets(&files, "Child.java", &keys[2]).is_empty());
        assert_eq!(
            targets(&files, "Child.java", &keys[3]),
            [where_is("Base.java", base, "set")]
        );
        assert_eq!(
            targets(&files, "Base.java", "all.a.Base#set($0)"),
            [where_is("Child.java", child, "set")]
        );
    }

    #[test]
    fn a_generic_child_with_a_raw_parent_does_not_guess_the_positions() {
        // 父类是原始类型时，子类的类型变量不知道对应父类的哪一个，不发布按位置替换的 key。
        let base = "package a;\ninterface Base<T> {\n  void set(T value);\n}\n";
        let child = "package a;\nclass Child<U> extends Base {\n  public void set(U value) {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        let keys = keys_at(&files, "Child.java", "set", |edges| &edges.markers);
        assert_eq!(
            keys,
            [
                "all.a.Child#set(U)",
                "all.a.Child#set($0)",
                "super.a.Base#set(U)"
            ]
        );
        assert!(targets(&files, "Child.java", &keys[2]).is_empty());
    }

    #[test]
    fn a_generic_injected_field_gets_its_bean_icon() {
        let page = "package a;\n@Component\nclass Page<T> {\n}\n";
        let demo = "package a;\nclass Demo {\n  @Autowired\n  Page<User> users;\n}\n";
        let files = [index("Page.java", page), index("Demo.java", demo)];
        assert_eq!(
            marker_targets(&files, "Demo.java", "users"),
            [where_is("Page.java", page, "Page")]
        );
    }

    #[test]
    fn overloads_in_different_packages_do_not_share_a_key() {
        // 维护者第二轮评审的第 1 个用例。
        let base = "package a;\ninterface Base { void save(alpha.User value); }\n";
        let child = "package a;\nclass Child implements Base {\n    public void save(alpha.User value) {}\n    public void save(beta.User value) {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        let down = keys_at(&files, "Base.java", "save", |edges| &edges.markers);
        assert_eq!(down, ["all.a.Base#save(alpha.User)"]);
        assert_eq!(
            targets(&files, "Base.java", &down[0]),
            [where_is("Child.java", child, "save(alpha.User value")]
        );
        let up = keys_at(&files, "Child.java", "save", |edges| &edges.markers);
        assert_eq!(
            up,
            [
                "all.a.Child#save(alpha.User)",
                "super.a.Base#save(alpha.User)",
                "all.a.Child#save(beta.User)",
                "super.a.Base#save(beta.User)",
            ]
        );
        assert_eq!(
            targets(&files, "Child.java", &up[1]),
            [where_is("Base.java", base, "save")]
        );
        assert!(targets(&files, "Child.java", &up[3]).is_empty());
    }

    #[test]
    fn an_imported_type_resolves_to_its_package() {
        let base = "package b;\nimport alpha.User;\ninterface Base { void save(User value); }\n";
        let wrong = "package a;\nimport beta.User;\nclass Wrong implements b.Base {\n    public void save(User value) {}\n}\n";
        let right = "package a;\nimport alpha.User;\nclass Right implements b.Base {\n    public void save(User value) {}\n}\n";
        let files = [
            index("b/Base.java", base),
            index("a/Wrong.java", wrong),
            index("a/Right.java", right),
        ];
        // Wrong 导入的是 beta.User，它的方法不是对 Base.save(alpha.User) 的重写。
        let wrong_up = keys_at(&files, "a/Wrong.java", "save", |edges| &edges.markers);
        assert_eq!(
            wrong_up,
            [
                "all.a.Wrong#save(beta.User)",
                "super.b.Base#save(beta.User)"
            ]
        );
        assert!(targets(&files, "a/Wrong.java", &wrong_up[1]).is_empty());
        let right_up = keys_at(&files, "a/Right.java", "save", |edges| &edges.markers);
        assert_eq!(
            right_up,
            [
                "all.a.Right#save(alpha.User)",
                "super.b.Base#save(alpha.User)"
            ]
        );
        assert_eq!(
            targets(&files, "a/Right.java", &right_up[1]),
            [where_is("b/Base.java", base, "save")]
        );
        let down = keys_at(&files, "b/Base.java", "save", |edges| &edges.markers);
        assert_eq!(down, ["all.b.Base#save(alpha.User)"]);
        assert_eq!(
            targets(&files, "b/Base.java", &down[0]),
            [where_is("a/Right.java", right, "save")]
        );
    }

    #[test]
    fn wildcard_imports_resolve_types_before_override_keys() {
        let base = "package api;\nimport java.util.*;\ninterface Base { void save(List<String> values); }\n";
        let child = "package impl;\nimport java.util.*;\nclass Child implements api.Base {\n    public void save(List<String> values) {}\n}\n";
        let files = [index("api/Base.java", base), index("impl/Child.java", child)];
        // 两边的 List 都来自 java.util.*，规范名必须一致，跨包重写关系才成立。
        let up = resolvable_markers(&files, "impl/Child.java", "save");
        assert_eq!(up, ["super.api.Base#save(java.util.List)"]);
        assert_eq!(
            targets(&files, "impl/Child.java", &up[0]),
            [where_is("api/Base.java", base, "save")]
        );
        let down = resolvable_markers(&files, "api/Base.java", "save");
        assert_eq!(down, ["all.api.Base#save(java.util.List)"]);
        assert_eq!(
            targets(&files, "api/Base.java", &down[0]),
            [where_is("impl/Child.java", child, "save")]
        );
    }

    #[test]
    fn explicit_import_wins_over_a_wildcard_import() {
        let base = "package api;\nimport java.util.*;\ninterface Base { void save(List value); }\n";
        let child = "package impl;\nimport java.util.*;\nimport my.List;\nclass Child implements api.Base {\n    public void save(List value) {}\n}\n";
        let files = [index("api/Base.java", base), index("impl/Child.java", child)];
        // 子类显式导入 my.List，父类的 List 来自 java.util.*，两者不是同一个类型。
        let up = keys_at(&files, "impl/Child.java", "save", |edges| &edges.markers);
        assert_eq!(
            up,
            [
                "all.impl.Child#save(my.List)",
                "super.api.Base#save(my.List)"
            ]
        );
        assert!(targets(&files, "impl/Child.java", &up[1]).is_empty());
    }

    #[test]
    fn same_package_type_wins_over_a_wildcard_import() {
        let base = "package a;\nimport java.util.*;\nclass List {}\ninterface Base { void save(List value); }\n";
        let child = "package a;\nimport java.util.*;\nclass List {}\nclass Child implements Base {\n    public void save(List value) {}\n}\n";
        let files = [index("a/Base.java", base), index("a/Child.java", child)];
        // 同包声明的 List 优先于 java.util.*，两边都必须是 a.List。
        let up = keys_at(&files, "a/Child.java", "save", |edges| &edges.markers);
        assert_eq!(up, ["all.a.Child#save(a.List)", "super.a.Base#save(a.List)"]);
        assert_eq!(
            targets(&files, "a/Child.java", &up[1]),
            [where_is("a/Base.java", base, "save")]
        );
    }

    #[test]
    fn wildcard_imports_resolve_parent_types() {
        let base = "package api;\ninterface Base { void run(); }\n";
        let child = "package app;\nimport api.*;\nclass Child implements api.Base {\n    public void run() {}\n}\n";
        let files = [index("api/Base.java", base), index("app/Child.java", child)];
        let up = keys_at(&files, "app/Child.java", "run", |edges| &edges.markers);
        assert_eq!(up, ["all.app.Child#run()", "super.api.Base#run()"]);
        assert_eq!(
            targets(&files, "app/Child.java", &up[1]),
            [where_is("api/Base.java", base, "run")]
        );
        assert_eq!(
            marker_targets(&files, "api/Base.java", "run"),
            [where_is("app/Child.java", child, "run")]
        );
    }

    #[test]
    fn wildcard_imports_resolve_receiver_types() {
        let api = "package api;\nimport java.util.*;\ninterface Base { void save(List<String> values); }\n";
        let demo = "package app;\nimport api.*;\nimport api.Base;\nclass Demo {\n    void go(Base base) { base.save(null); }\n}\n";
        let files = [index("api/Base.java", api), index("app/Demo.java", demo)];
        assert_eq!(
            reference_targets(&files, "app/Demo.java", "save"),
            [where_is("api/Base.java", api, "save")]
        );
    }

    #[test]
    fn static_wildcard_import_is_not_a_type_import() {
        let text = "package a;\nimport static java.util.Collections.*;\nclass Demo {\n    void go() { emptyList(); }\n}\n";
        let model = parse_java(text);
        assert!(model.imports.is_empty());
        assert!(model.on_demand.is_empty());
    }

    #[test]
    fn java_lang_types_survive_a_wildcard_import() {
        let base = "package api;\nimport java.util.*;\ninterface Base { void save(String value); }\n";
        let child = "package impl;\nimport java.util.*;\nclass Child implements api.Base {\n    public void save(String value) {}\n}\n";
        let files = [index("api/Base.java", base), index("impl/Child.java", child)];
        // String 必须解析成 java.lang.String，而不是不存在的 java.util.String。
        assert_eq!(
            resolvable_markers(&files, "impl/Child.java", "save"),
            ["super.api.Base#save(java.lang.String)"]
        );
        assert_eq!(
            resolvable_markers(&files, "api/Base.java", "save"),
            ["all.api.Base#save(java.lang.String)"]
        );
    }

    #[test]
    fn wildcard_imports_do_not_duplicate_arrows() {
        let base = "package a;\nimport java.util.*;\ninterface Base { void save(List<String> values); }\n";
        let child = "package a;\nimport java.util.*;\nclass Child implements Base {\n    public void save(List<String> values) {}\n}\n";
        let files = [index("a/Base.java", base), index("a/Child.java", child)];
        // 两个文件有相同的两个候选，但只发布一个主候选标记，箭头不能重复。
        assert_eq!(
            resolvable_markers(&files, "a/Child.java", "save"),
            ["super.a.Base#save(java.util.List)"]
        );
        assert_eq!(
            resolvable_markers(&files, "a/Base.java", "save"),
            ["all.a.Base#save(java.util.List)"]
        );
    }

    #[test]
    fn a_type_written_qualified_or_imported_is_the_same() {
        let base = "package b;\ninterface Base { void save(alpha.User value); }\n";
        let child = "package a;\nimport alpha.User;\nclass Child implements b.Base {\n    public void save(User value) {}\n}\n";
        let files = [index("b/Base.java", base), index("a/Child.java", child)];
        let up = keys_at(&files, "a/Child.java", "save", |edges| &edges.markers);
        assert_eq!(
            up,
            [
                "all.a.Child#save(alpha.User)",
                "super.b.Base#save(alpha.User)"
            ]
        );
        assert_eq!(
            targets(&files, "a/Child.java", &up[1]),
            [where_is("b/Base.java", base, "save")]
        );
        assert_eq!(
            marker_targets(&files, "b/Base.java", "save"),
            [where_is("a/Child.java", child, "save")]
        );
    }

    #[test]
    fn java_lang_types_link_across_packages() {
        // 两个文件在不同的包里，`String` 在两边都要解析成同一个类型。
        let base = "package b;\ninterface Base { void save(String s, int n); }\n";
        let child = "package a;\nclass Child implements b.Base {\n    public void save(String s, int n) {}\n}\n";
        let files = [index("b/Base.java", base), index("a/Child.java", child)];
        let up = keys_at(&files, "a/Child.java", "save", |edges| &edges.markers);
        assert_eq!(
            up,
            [
                "all.a.Child#save(java.lang.String,int)",
                "super.b.Base#save(java.lang.String,int)"
            ]
        );
        assert_eq!(
            targets(&files, "a/Child.java", &up[1]),
            [where_is("b/Base.java", base, "save")]
        );
        assert_eq!(
            marker_targets(&files, "b/Base.java", "save"),
            [where_is("a/Child.java", child, "save")]
        );
    }

    #[test]
    fn same_named_types_from_different_packages_do_not_link() {
        // 父类和子类在不同的包里，各有一个不带导入的 `User`，它们是两个不同的类型。
        let base = "package b;\ninterface Base { void save(User value); }\n";
        let child =
            "package a;\nclass Child implements b.Base {\n    public void save(User value) {}\n}\n";
        let files = [index("b/Base.java", base), index("a/Child.java", child)];
        let up = keys_at(&files, "a/Child.java", "save", |edges| &edges.markers);
        assert_eq!(
            up,
            ["all.a.Child#save(a.User)", "super.b.Base#save(a.User)"]
        );
        assert!(targets(&files, "a/Child.java", &up[1]).is_empty());
    }

    #[test]
    fn type_arguments_are_substituted_by_position() {
        // 维护者第二轮评审的第 2 个用例。
        let base = "package a;\ninterface Base<K, V> { void put(K key, V value); }\n";
        let child = "package a;\nclass Child implements Base<String, Integer> {\n    public void put(String key, Integer value) {}\n    public void put(Integer key, String value) {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        let down = keys_at(&files, "Base.java", "put", |edges| &edges.markers);
        assert_eq!(down, ["all.a.Base#put(K,V)", "all.a.Base#put($0,$1)"]);
        assert!(targets(&files, "Base.java", &down[0]).is_empty());
        // 只有第一个 put(String, Integer) 实现了 Base<String, Integer> 的 put(K, V)。
        assert_eq!(
            targets(&files, "Base.java", &down[1]),
            [where_is("Child.java", child, "put")]
        );
        let first = keys_on(&files, "Child.java", 2, |edges| &edges.markers);
        assert_eq!(
            first,
            [
                "all.a.Child#put(java.lang.String,java.lang.Integer)",
                "super.a.Base#put(java.lang.String,java.lang.Integer)",
                "super.a.Base#put($0,$1)",
                "super.a.Base#put($0,java.lang.Integer)",
                "super.a.Base#put(java.lang.String,$1)",
            ]
        );
        assert_eq!(
            resolvable_markers(&files, "Child.java", "put").len(),
            1,
            "the second put must not link"
        );
        assert_eq!(
            targets(&files, "Child.java", "super.a.Base#put($0,$1)"),
            [where_is("Base.java", base, "put")]
        );
        // 第二个方法 put(Integer, String) 的参数顺序和父类的类型变量相反，它的候选 key 是 ($1,$0) 一族。
        let reversed = keys_on(&files, "Child.java", 3, |edges| &edges.markers);
        assert_eq!(
            reversed,
            [
                "all.a.Child#put(java.lang.Integer,java.lang.String)",
                "super.a.Base#put(java.lang.Integer,java.lang.String)",
                "super.a.Base#put($1,$0)",
                "super.a.Base#put($1,java.lang.String)",
                "super.a.Base#put(java.lang.Integer,$0)",
            ]
        );
        for key in &reversed[1..] {
            assert!(targets(&files, "Child.java", key).is_empty(), "{key}");
        }
    }

    #[test]
    fn equal_type_arguments_leave_exactly_one_resolvable_arrow() {
        // 两个类型实参是同一个类型时，每个位置都有两种可能，全部列出，但只能有一个箭头解析得到。
        let base = "package a;\ninterface Base<K, V> { void put(K key, V value); }\n";
        let child = "package a;\nclass Child implements Base<String, String> {\n    public void put(String a, String b) {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        assert_eq!(
            resolvable_markers(&files, "Child.java", "put"),
            ["super.a.Base#put($0,$1)"]
        );
        assert_eq!(
            targets(&files, "Base.java", "all.a.Base#put($0,$1)"),
            [where_is("Child.java", child, "put")]
        );
    }

    #[test]
    fn a_concrete_parameter_equal_to_a_type_argument_does_not_duplicate_the_arrow() {
        let base = "package a;\ninterface Base<T> { void tag(String s); void set(T value); }\n";
        let child = "package a;\nclass Child implements Base<String> {\n  public void tag(String s) {}\n  public void set(String value) {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        assert_eq!(
            resolvable_markers(&files, "Child.java", "tag"),
            ["super.a.Base#tag(java.lang.String)"]
        );
        assert_eq!(
            resolvable_markers(&files, "Child.java", "set"),
            ["super.a.Base#set($0)"]
        );
        assert_eq!(
            marker_targets(&files, "Base.java", "tag"),
            [where_is("Child.java", child, "tag")]
        );
        assert_eq!(
            targets(&files, "Base.java", "all.a.Base#set($0)"),
            [where_is("Child.java", child, "set")]
        );
    }

    #[test]
    fn a_concrete_parameter_next_to_a_type_variable_is_kept() {
        let base = "package a;\ninterface Base<T> { void put(T key, int count); }\n";
        let child = "package a;\nclass Child implements Base<String> {\n  public void put(String key, int count) {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        assert_eq!(
            keys_at(&files, "Base.java", "put", |edges| &edges.markers),
            ["all.a.Base#put(T,int)", "all.a.Base#put($0,int)"]
        );
        assert_eq!(
            resolvable_markers(&files, "Child.java", "put"),
            ["super.a.Base#put($0,int)"]
        );
        assert_eq!(
            targets(&files, "Base.java", "all.a.Base#put($0,int)"),
            [where_is("Child.java", child, "put")]
        );
    }

    #[test]
    fn a_method_type_variable_is_matched_by_its_position() {
        // 方法自己的类型变量按它在方法里的序号匹配，名字不同也能对上。
        let base = "package a;\ninterface Repo { <T> T find(T id); }\n";
        let child = "package a;\nclass RepoImpl implements Repo {\n  public <U> U find(U id) { return null; }\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        assert_eq!(
            keys_at(&files, "Base.java", "find", |edges| &edges.markers),
            [
                "all.a.Repo#find(T)",
                "all.a.Repo#find(#0)",
                "all.a.Repo#find(java.lang.Object)"
            ]
        );
        assert_eq!(
            resolvable_markers(&files, "Child.java", "find"),
            ["super.a.Repo#find(#0)"]
        );
        assert_eq!(
            targets(&files, "Base.java", "all.a.Repo#find(#0)"),
            [where_is("Child.java", child, "find")]
        );
    }

    #[test]
    fn a_type_variable_declared_by_the_method_shadows_the_class_one() {
        let base = "package a;\ninterface Base<T> { <T> void use(T t); void keep(T t); }\n";
        let child = "package a;\nclass Child implements Base<String> {\n  public <X> void use(X t) {}\n  public void keep(String t) {}\n}\n";
        let files = [index("Base.java", base), index("Child.java", child)];
        let declared: Vec<&str> = files[0]
            .2
            .markers
            .iter()
            .map(|anchor| anchor.key.as_str())
            .collect();
        assert_eq!(
            declared,
            [
                "all.a.Base#use(T)",
                "all.a.Base#use(#0)",
                "all.a.Base#use(java.lang.Object)",
                "all.a.Base#keep(T)",
                "all.a.Base#keep($0)"
            ]
        );
        assert_eq!(
            resolvable_markers(&files, "Child.java", "use"),
            ["super.a.Base#use(#0)"]
        );
        assert_eq!(
            resolvable_markers(&files, "Child.java", "keep"),
            ["super.a.Base#keep($0)"]
        );
    }

    #[test]
    fn a_wildcard_type_argument_keeps_the_following_positions() {
        let base = "package a;\ninterface Base<T, U> { void set(U value); }\n";
        let files = [
            index("Base.java", base),
            index(
                "Right.java",
                "package a;\nclass Right implements Base<String, Integer> {\n  public void set(Integer value) {}\n}\n",
            ),
            index(
                "Wrong.java",
                "package a;\nclass Wrong implements Base<String, ? extends Number> {\n  public void set(Integer value) {}\n}\n",
            ),
        ];
        // 父类的 U 对应第二个实参，所以序号是 1，第一个实参是通配符也不会让它错位。
        assert_eq!(
            keys_at(&files, "Base.java", "set", |edges| &edges.markers),
            ["all.a.Base#set(U)", "all.a.Base#set($1)"]
        );
        assert_eq!(
            resolvable_markers(&files, "Right.java", "set"),
            ["super.a.Base#set($1)"]
        );
        // Wrong 的第二个实参是通配符，解析不出类型，Integer 对不上它。
        assert!(resolvable_markers(&files, "Wrong.java", "set").is_empty());
    }

    #[test]
    fn a_static_import_is_not_a_type_import() {
        let text = "package a;\nimport java.util.List;\nimport static java.util.Objects.requireNonNull;\nclass Demo {\n}\n";
        let model = parse_java(text);
        assert_eq!(
            model.imports,
            vec![("List".to_owned(), "java.util.List".to_owned())]
        );
    }

    #[test]
    fn generic_and_erased_parameter_types_are_the_same_type() {
        let base = "package b;\nimport java.util.List;\ninterface Base { void save(List<String> items, java.util.Map<String, Integer> map); }\n";
        let child = "package a;\nimport java.util.List;\nimport java.util.Map;\nclass Child implements b.Base {\n  public void save(java.util.List<Integer> items, Map<String, String> map) {}\n}\n";
        let files = [index("b/Base.java", base), index("a/Child.java", child)];
        let up = keys_at(&files, "a/Child.java", "save", |edges| &edges.markers);
        assert_eq!(
            up,
            [
                "all.a.Child#save(java.util.List,java.util.Map)",
                "super.b.Base#save(java.util.List,java.util.Map)"
            ]
        );
        assert_eq!(
            targets(&files, "a/Child.java", &up[1]),
            [where_is("b/Base.java", base, "save")]
        );
    }

    #[test]
    fn whitespace_does_not_move_method_or_call_name_anchors() {
        let text = "class Demo {\n  void run \n  (Service service) { service.save \n    (); }\n}\n";
        let (_, _, edges) = index("Demo.java", text);
        assert!(
            edges
                .definitions
                .iter()
                .any(|a| a.key == "Demo#run(Service)" && range_text(text, a.range) == "run")
        );
        assert!(
            edges
                .references
                .iter()
                .any(|a| a.key == "Service#save/0" && range_text(text, a.range) == "save")
        );
    }

    #[test]
    fn annotation_class_literals_and_arrays_do_not_hide_the_class() {
        for annotation in [
            "@Import(Other.class)",
            "@Import({Other.class, More.class})",
            "@Name(\"Demo\")",
            "@org.springframework.stereotype.Service",
        ] {
            let text = format!("{annotation}\nclass Demo {{ void run() {{}} }}");
            let model = parse_java(&text);
            assert_eq!(model.types.len(), 1, "{annotation}");
            assert_eq!(model.types[0].name, "Demo", "{annotation}");
            assert_eq!(range_text(&text, model.types[0].name_range), "Demo");
            assert_eq!(model.types[0].name_range.start.line, 1);
            assert_eq!(model.types[0].methods.len(), 1);
        }
    }

    #[test]
    fn delimiters_in_literals_and_comments_do_not_swallow_later_methods() {
        let text = "class Demo {\n  void first(Service service) { service.save(\"(\"); service.save(/* ) */ \"x\"); }\n  void next() {}\n}\n";
        let model = parse_java(text);
        assert_eq!(
            model.types[0]
                .methods
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>(),
            ["first", "next"]
        );
        assert_eq!(model.calls.len(), 2);
        let annotated = "class Demo { @Anno(value=\")\") void run() {} void next() {} }";
        assert_eq!(parse_java(annotated).types[0].methods.len(), 2);
        let block = "class Demo { void run(Service service) { service.save(\"\"\"\n(\n\"\"\"); } void next() {} }";
        assert_eq!(parse_java(block).types[0].methods.len(), 2);
    }

    #[test]
    fn qualified_return_types_and_injected_fields_keep_their_annotations() {
        let text = "package a;\nclass Demo {\n @Autowired private b.Service service;\n @Bean public java.util.List<String> users() { return null; }\n private b.User hidden() { return null; }\n}\n";
        let model = parse_java(text);
        assert_eq!(model.types[0].fields.len(), 1);
        assert_eq!(model.types[0].fields[0].type_name, "b.Service");
        assert!(model.types[0].methods[0].bean);
        assert_eq!(
            model.types[0].methods[0].return_type,
            "java.util.List<String>"
        );
        assert!(!model.types[0].methods[1].overriding);
        let (_, _, edges) = index("Demo.java", text);
        assert!(edges.markers.iter().any(|a| a.key == "bean.b.Service#bean"));
        assert!(
            edges
                .definitions
                .iter()
                .any(|a| a.key == "bean.java.util.List#bean")
        );
    }

    #[test]
    fn private_and_static_parent_methods_are_not_override_targets() {
        let base = "class Base { private void run() {} private static void load() {} public void keep() {} }";
        let child = "class Child extends Base { public void run() {} public void load() {} public void keep() {} }";
        let files = [index("Base.java", base), index("Child.java", child)];
        assert!(targets(&files, "Child.java", "super.Base#run()").is_empty());
        assert!(targets(&files, "Child.java", "super.Base#load()").is_empty());
        assert!(reference_targets(&files, "Child.java", "run").is_empty());
        assert!(reference_targets(&files, "Child.java", "load").is_empty());
        assert_eq!(
            reference_targets(&files, "Child.java", "keep"),
            [where_is("Base.java", base, "keep")]
        );
        assert_eq!(
            targets(&files, "Child.java", "super.Base#keep()"),
            [where_is("Base.java", base, "keep")]
        );
        let root = "class Root { public void keep() {} }";
        let middle = "class Middle extends Root {}";
        let leaf = "class Leaf extends Middle { public void keep() {} }";
        let chain = [
            index("Root.java", root),
            index("Middle.java", middle),
            index("Leaf.java", leaf),
        ];
        assert_eq!(
            targets(&chain, "Leaf.java", "super.Middle#keep()"),
            [where_is("Root.java", root, "keep")]
        );
    }

    #[test]
    fn array_type_arguments_match_the_whole_argument_before_adding_dimensions() {
        let base = "interface Base<T> { void set(T value); void many(T[] values); }";
        let child = "class Child implements Base<String[]> { public void set(String[] value) {} public void many(String[][] values) {} }";
        let files = [index("Base.java", base), index("Child.java", child)];
        assert_eq!(
            resolvable_markers(&files, "Child.java", "set"),
            ["super.Base#set($0)"]
        );
        assert_eq!(
            resolvable_markers(&files, "Child.java", "many"),
            ["super.Base#many($0[])"]
        );
        assert_eq!(
            targets(&files, "Child.java", "super.Base#set($0)"),
            [where_is("Base.java", base, "set")]
        );
        assert_eq!(
            targets(&files, "Child.java", "super.Base#many($0[])"),
            [where_is("Base.java", base, "many")]
        );
    }

    #[test]
    fn final_annotated_and_generic_parameters_supply_receiver_types() {
        let text = "package a;\nimport b.Service;\nimport java.util.List;\nclass Demo {\n void go(final Service service, @Anno(value=\"x y\") Service other, List<String> items) { service.save(); other.save(); items.clear(); }\n}\n";
        let (_, _, edges) = index("Demo.java", text);
        let references: Vec<_> = edges.references.iter().map(|a| a.key.as_str()).collect();
        assert_eq!(
            references,
            [
                "b.Service#save/0",
                "b.Service#save/0",
                "java.util.List#clear/0"
            ]
        );
        assert_eq!(
            parameter_type("(Service user_other, Service user)", "user"),
            Some("Service".into())
        );
    }

    #[test]
    fn injected_fields_are_resolved_in_the_enclosing_class() {
        let text = "package a;\nclass One { @Autowired First service; void go() { service.save(); } }\nclass Two { @Autowired Second service; void go() { service.save(); } }\n";
        let (_, _, edges) = index("Services.java", text);
        assert_eq!(
            edges
                .references
                .iter()
                .map(|a| a.key.as_str())
                .collect::<Vec<_>>(),
            ["a.First#save/0", "a.Second#save/0"]
        );
    }

    #[test]
    fn calls_nested_in_argument_lists_are_indexed() {
        let text = "class Demo { void go(Outer outer, Inner inner) { outer.save(inner.load(inner.find())); } }";
        let model = parse_java(text);
        assert_eq!(
            model
                .calls
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["save", "load", "find"]
        );
        let (_, _, edges) = index("Demo.java", text);
        assert_eq!(
            edges
                .references
                .iter()
                .map(|a| a.key.as_str())
                .collect::<Vec<_>>(),
            ["Outer#save/1", "Inner#load/1", "Inner#find/0"]
        );
    }

    #[test]
    fn call_argument_count_ignores_literal_commas_arrays_and_comparisons() {
        let text = "class Demo { void go(Service service, int a, int b) { service.save(\"a,b\"); service.save(new int[]{1,2}, a); service.save(a < b, a); service.save(a < b, a > b); service.save(/* , */ a, b); } }";
        let model = parse_java(text);
        assert_eq!(
            model.calls.iter().map(|c| c.parameters).collect::<Vec<_>>(),
            [1, 2, 2, 2, 2]
        );
        assert_eq!(
            parameter_erasures("(@Anno(value=\"a,b\") int a, int b)").len(),
            2
        );
        assert_eq!(count_arguments("(/* comment */)"), 0);
        assert_eq!(count_arguments("(new Map<String, List<Integer>>(), a)"), 2);
    }

    #[test]
    fn index_output_stays_inside_the_hosts_per_document_limits() {
        let mut methods = String::new();
        for n in 0..260 {
            methods.push_str(&format!(
                "public void m{n}(String a, String b, String c) {{}}\n"
            ));
        }
        let text = format!("class Child implements Base<String> {{ {methods} }}");
        let (_, _, edges) = index("Child.java", &text);
        assert!(edges.definitions.len() + edges.references.len() <= 4096);
        assert!(edges.markers.len() <= 4096);
        assert!(
            edges
                .definitions
                .iter()
                .any(|a| a.key == "Child#m0(java.lang.String,java.lang.String,java.lang.String)")
        );
        let parents = (0..100)
            .map(|n| format!("Parent{n}"))
            .collect::<Vec<_>>()
            .join(",");
        let (_, _, edges) = index(
            "Many.java",
            &format!("class Many implements {parents} {{}}"),
        );
        assert!(edges.aliases.len() <= 256);
        let name = "A".repeat(1100);
        let (_, _, edges) = index(
            "Long.java",
            &format!("class Long {{ void run({name} value) {{}} }}"),
        );
        assert!(
            edges
                .definitions
                .iter()
                .chain(&edges.references)
                .chain(&edges.markers)
                .all(|a| a.key.len() <= 1024)
        );
    }

    fn pr463_marker_targets(
        files: &[(String, String, Edges)],
        path: &str,
        word: &str,
    ) -> Vec<String> {
        let mut found: Vec<String> = keys_at(files, path, word, |edges| &edges.markers)
            .iter()
            .flat_map(|key| targets(files, path, key))
            .collect();
        found.sort();
        found.dedup();
        found
    }

    #[test]
    fn pr463_01_qualified_parameter_identity() {
        let parent = "package p; interface Parent { void save(alpha.User value); }";
        let child =
            "package p; class Child implements Parent { public void save(beta.User value) {} }";
        let files = [index("Parent.java", parent), index("Child.java", child)];
        assert!(pr463_marker_targets(&files, "Parent.java", "save").is_empty());
        assert!(pr463_marker_targets(&files, "Child.java", "save").is_empty());
        assert!(
            files[1]
                .2
                .definitions
                .iter()
                .any(|a| a.key == "p.Child#save/1")
        );
    }

    #[test]
    fn pr463_01_explicit_import_identity() {
        let parent = "package p; import alpha.User; interface Parent { void save(User value); }";
        let wrong = "package p; import beta.User; class Wrong implements Parent { public void save(User value) {} }";
        let right = "package p; import alpha.User; class Right implements Parent { public void save(User value) {} }";
        let files = [
            index("Parent.java", parent),
            index("Wrong.java", wrong),
            index("Right.java", right),
        ];
        assert_eq!(
            pr463_marker_targets(&files, "Parent.java", "save"),
            [where_is("Right.java", right, "save")]
        );
        assert!(pr463_marker_targets(&files, "Wrong.java", "save").is_empty());
        assert_eq!(
            pr463_marker_targets(&files, "Right.java", "save"),
            [where_is("Parent.java", parent, "save")]
        );
    }

    #[test]
    fn pr463_02_ordered_class_variables() {
        let parent = "interface Parent<A, B> { void m(A a, B b); }";
        let child = "class Child implements Parent<String, Integer> { public void m(String a, Integer b) {} public void m(Integer a, String b) {} }";
        let files = [index("Parent.java", parent), index("Child.java", child)];
        assert_eq!(
            pr463_marker_targets(&files, "Parent.java", "m"),
            [where_is("Child.java", child, "m(String")]
        );
        let wrong = "class Wrong implements Parent<String, Integer> { public void m(Integer a, String b) {} }";
        let files = [index("Parent.java", parent), index("Wrong.java", wrong)];
        assert!(pr463_marker_targets(&files, "Wrong.java", "m").is_empty());
    }

    #[test]
    fn pr463_02_fixed_parameter_next_to_variable() {
        let parent = "interface Parent<T> { void map(T value, String key); }";
        let child = "class Child implements Parent<String> { public void map(String value, String key) {} }";
        let files = [index("Parent.java", parent), index("Child.java", child)];
        assert_eq!(
            pr463_marker_targets(&files, "Parent.java", "map"),
            [where_is("Child.java", child, "map")]
        );
        assert_eq!(
            pr463_marker_targets(&files, "Child.java", "map"),
            [where_is("Parent.java", parent, "map")]
        );
    }

    #[test]
    fn pr463_03_dotted_returns_preserve_modifiers_and_bean() {
        let parent = "class Parent { public java.util.List<String> values() { return null; } }";
        let child = "class Child extends Parent { @Bean private java.util.List<String> values() { return null; } @Bean static java.util.List<String> cached() { return null; } }";
        let model = parse_java(child);
        assert_eq!(model.types[0].methods.len(), 2);
        for method in &model.types[0].methods {
            assert!(method.bean, "{} lost @Bean", method.name);
            assert!(!method.overriding, "{} lost its modifier", method.name);
            assert_eq!(method.return_type, "java.util.List<String>");
        }
        let files = [index("Parent.java", parent), index("Child.java", child)];
        assert!(pr463_marker_targets(&files, "Child.java", "values").is_empty());
        assert!(
            files[1]
                .2
                .definitions
                .iter()
                .any(|a| a.key == "bean.java.util.List#bean")
        );
    }

    #[test]
    fn pr463_04_method_name_ends_at_the_token() {
        for gap in [" ", "\n    ", " /* comment */ \n "] {
            let text = format!("class Child {{ void save{gap}() {{}} }}");
            let model = parse_java(&text);
            assert_eq!(
                range_text(&text, model.types[0].methods[0].name_range),
                "save",
                "{gap:?}"
            );
            let (_, _, edges) = index("Child.java", &text);
            assert!(
                edges
                    .definitions
                    .iter()
                    .filter(|a| a.key.contains("#save"))
                    .all(|a| range_text(&text, a.range) == "save")
            );
        }
    }

    #[test]
    fn pr463_05_permits_terminates_parent_clause() {
        for header in [
            "sealed class Mid extends Root permits Leaf",
            "sealed interface Mid extends Root permits Leaf",
            "sealed class Mid extends Root implements Task permits Leaf",
        ] {
            let text = format!("{header} {{ public void run() {{}} }}");
            let model = parse_java(&text);
            let expected = if header.contains("implements") {
                vec!["Root", "Task"]
            } else {
                vec!["Root"]
            };
            assert_eq!(parent_names(&model.types[0].parents), expected, "{header}");
            let root = "class Root { public void run() {} }";
            let files = [index("Root.java", root), index("Mid.java", &text)];
            assert_eq!(
                pr463_marker_targets(&files, "Mid.java", "run"),
                [where_is("Root.java", root, "run")]
            );
        }
        let model = parse_java("sealed class Mid extends nested.permits.Root permits Leaf {}");
        assert_eq!(
            parent_names(&model.types[0].parents),
            ["nested.permits.Root"]
        );
    }

    #[test]
    fn pr463_06_annotation_substring_is_not_the_type_name() {
        let text = "@Tag(\"Childhood\") class Child { public void run() {} }";
        let model = parse_java(text);
        assert_eq!(model.types[0].name, "Child");
        assert_eq!(range_text(text, model.types[0].name_range), "Child");
        assert_eq!(
            model.types[0].name_range.start.character,
            text.find("class Child").unwrap() as u32 + 6
        );
        let (_, _, edges) = index("Child.java", text);
        assert!(edges.definitions.iter().any(|a| a.key == "Child#run/0"));
        assert!(
            !edges
                .definitions
                .iter()
                .any(|a| a.key.starts_with("Childhood#"))
        );
    }

    #[test]
    fn pr463_07_unbounded_method_variable_erases_to_object() {
        let parent = "class Base { public <T> void take(T value) {} }";
        let child = "class Child extends Base { public void take(Object value) {} }";
        let files = [index("Base.java", parent), index("Child.java", child)];
        assert_eq!(
            pr463_marker_targets(&files, "Child.java", "take"),
            [where_is("Base.java", parent, "take")]
        );
        assert_eq!(
            pr463_marker_targets(&files, "Base.java", "take"),
            [where_is("Child.java", child, "take")]
        );
    }

    #[test]
    fn pr463_07_bounded_method_variable_erases_to_first_bound() {
        for bound in [
            "Number",
            "Number & java.io.Serializable",
            "java.lang.Number",
        ] {
            let parent =
                format!("class Base {{ public <T extends {bound}> void take(T value) {{}} }}");
            let child = "class Child extends Base { public void take(Number value) {} }";
            let wrong = "class Wrong extends Base { public void take(Object value) {} }";
            let files = [
                index("Base.java", &parent),
                index("Child.java", child),
                index("Wrong.java", wrong),
            ];
            assert_eq!(
                pr463_marker_targets(&files, "Child.java", "take"),
                [where_is("Base.java", &parent, "take")],
                "{bound}"
            );
            assert_eq!(
                pr463_marker_targets(&files, "Base.java", "take"),
                [where_is("Child.java", child, "take")],
                "{bound}"
            );
            assert!(
                pr463_marker_targets(&files, "Wrong.java", "take").is_empty(),
                "{bound}"
            );
        }
    }

    #[test]
    fn pr463_08_annotation_literal_parentheses_do_not_enter_parameters() {
        for literal in ["\"(\"", "\")\"", "\"\\\"(,)//\"", "'('"] {
            let parent = format!(
                "interface Parent {{ void save(@Pattern(regexp={literal}) String x, int n); }}"
            );
            let child = "class Child implements Parent { public void save(String x, int n) {} }";
            let files = [index("Parent.java", &parent), index("Child.java", child)];
            assert_eq!(
                parse_java(&parent).types[0].methods[0].parameters,
                2,
                "{literal}"
            );
            assert_eq!(
                pr463_marker_targets(&files, "Child.java", "save"),
                [where_is("Parent.java", &parent, "save")],
                "{literal}"
            );
            assert_eq!(
                pr463_marker_targets(&files, "Parent.java", "save"),
                [where_is("Child.java", child, "save")],
                "{literal}"
            );
        }
    }

    #[test]
    fn pr463_09_post_name_array_dimensions_are_part_of_the_type() {
        let parent = "interface Parent { void save(String[] value); }";
        for parameter in [
            "String value []",
            "String value [ ]",
            "String[] value",
            "String ... value",
        ] {
            let child =
                format!("class Child implements Parent {{ public void save({parameter}) {{}} }}");
            let files = [index("Parent.java", parent), index("Child.java", &child)];
            assert_eq!(
                pr463_marker_targets(&files, "Child.java", "save"),
                [where_is("Parent.java", parent, "save")],
                "{parameter}"
            );
            assert_eq!(
                pr463_marker_targets(&files, "Parent.java", "save"),
                [where_is("Child.java", &child, "save")],
                "{parameter}"
            );
        }
    }

    #[test]
    fn pr463_10_comments_preserve_token_separation() {
        let parent = "interface Parent { void save(String value); }";
        for parameter in [
            "String/* note */value",
            "String// note\nvalue",
            "String/* note */ value",
        ] {
            let child =
                format!("class Child implements Parent {{ public void save({parameter}) {{}} }}");
            let files = [index("Parent.java", parent), index("Child.java", &child)];
            assert_eq!(
                pr463_marker_targets(&files, "Child.java", "save"),
                [where_is("Parent.java", parent, "save")],
                "{parameter}"
            );
            assert_eq!(
                pr463_marker_targets(&files, "Parent.java", "save"),
                [where_is("Child.java", &child, "save")],
                "{parameter}"
            );
        }
    }

    #[test]
    fn pr463_07_bound_erasure_handles_imports_chains_arrays_and_shadowing() {
        for (parameters, parent_type, child_type) in [
            ("<T extends java.util.List<String>>", "T", "java.util.List"),
            ("<U extends Number, T extends U>", "T[]", "Number[]"),
            ("<T extends U, U extends Number>", "T", "Number"),
            ("<T>", "T[][]", "Object[][]"),
        ] {
            let parent =
                format!("class Base {{ public {parameters} void take({parent_type} value) {{}} }}");
            let child =
                format!("class Child extends Base {{ public void take({child_type} value) {{}} }}");
            let files = [index("Base.java", &parent), index("Child.java", &child)];
            assert_eq!(
                pr463_marker_targets(&files, "Child.java", "take"),
                [where_is("Base.java", &parent, "take")],
                "{parameters}"
            );
            assert_eq!(
                pr463_marker_targets(&files, "Base.java", "take"),
                [where_is("Child.java", &child, "take")],
                "{parameters}"
            );
            assert_eq!(resolvable_markers(&files, "Child.java", "take").len(), 1);
        }
        let parent = "package p; import java.lang.Number; class Base<T> { public <T extends Number> void take(T value) {} }";
        let child =
            "package p; class Child extends Base<String> { public void take(Number value) {} }";
        let files = [index("Base.java", parent), index("Child.java", child)];
        assert_eq!(
            pr463_marker_targets(&files, "Child.java", "take"),
            [where_is("Base.java", parent, "take")]
        );
        assert_eq!(
            pr463_marker_targets(&files, "Base.java", "take"),
            [where_is("Child.java", child, "take")]
        );
    }

    #[test]
    fn pr463_07_erasure_does_not_enable_the_illegal_reverse_override() {
        let parent = "class Base { public void take(Object value) {} }";
        let child = "class Child extends Base { public <T> void take(T value) {} }";
        let files = [index("Base.java", parent), index("Child.java", child)];
        assert!(pr463_marker_targets(&files, "Child.java", "take").is_empty());
        assert!(pr463_marker_targets(&files, "Base.java", "take").is_empty());
    }

    #[test]
    fn pr463_07_erasure_does_not_expose_private_static_or_final_parent_methods() {
        for modifier in ["private", "public static", "public final"] {
            let parent = format!("class Base {{ {modifier} <T> void take(T value) {{}} }}");
            let child = "class Child extends Base { public void take(Object value) {} }";
            let files = [index("Base.java", &parent), index("Child.java", child)];
            assert!(
                pr463_marker_targets(&files, "Child.java", "take").is_empty(),
                "{modifier}"
            );
            assert!(
                pr463_marker_targets(&files, "Base.java", "take").is_empty(),
                "{modifier}"
            );
        }
    }

    #[test]
    fn pr463_08_annotation_removal_itself_skips_literal_parentheses() {
        for literal in ["\"(\"", "\")\""] {
            let plain =
                without_annotations(&format!("(@Pattern(regexp={literal}) String x, int n)"));
            assert!(plain.contains("String x"), "{literal}: {plain}");
            assert!(plain.contains("int n"), "{literal}: {plain}");
            assert!(!plain.contains('@'));
        }
    }

    #[test]
    fn array_injected_fields_point_to_the_component_bean() {
        let service = "package a;\n@Service\nclass UserService {}\n";
        let demo = "package a;\nclass Demo {\n    @Autowired\n    UserService[] services;\n}\n";
        let files = [index("UserService.java", service), index("Demo.java", demo)];
        assert_eq!(
            marker_targets(&files, "Demo.java", "services"),
            [where_is("UserService.java", service, "UserService")]
        );
    }

    #[test]
    fn text_blocks_do_not_swallow_later_methods() {
        let text = "package a;\nclass Demo {\n    String sql = \"\"\"\n        select 1;\n        \"\"\";\n    void run() {}\n}\n";
        let model = parse_java(text);
        assert_eq!(model.types[0].methods.len(), 1, "{:?}", model.types[0].methods);
        assert_eq!(model.types[0].methods[0].name, "run");
    }

    #[test]
    fn anonymous_class_methods_are_not_indexed() {
        let text = "package a;\nclass Demo {\n    Runnable r = new Runnable() {\n        public void run() {}\n    };\n}\n";
        let (_, _, edges) = index("Demo.java", text);
        assert!(
            !edges.definitions.iter().any(|anchor| anchor.key.contains("#run(")),
            "{:?}",
            edges.definitions.iter().map(|a| &a.key).collect::<Vec<_>>()
        );
    }

    #[test]
    fn lambda_field_does_not_swallow_later_methods() {
        let text = "package a;\nclass Demo {\n    Runnable r = () -> { System.out.println(\"x\"); };\n    void run() {}\n}\n";
        let model = parse_java(text);
        assert_eq!(model.types[0].methods.len(), 1, "{:?}", model.types[0].methods);
        assert_eq!(model.types[0].methods[0].name, "run");
    }

    #[test]
    fn multiple_injected_declarators_each_get_a_marker() {
        let service = "package a;\n@Service\nclass UserService {}\n";
        let demo = "package a;\nclass Demo {\n    @Autowired\n    UserService first, second;\n}\n";
        let files = [index("UserService.java", service), index("Demo.java", demo)];
        assert_eq!(
            keys_at(&files, "Demo.java", "first", |edges| &edges.markers),
            ["bean.a.UserService#bean"]
        );
        assert_eq!(
            keys_at(&files, "Demo.java", "second", |edges| &edges.markers),
            ["bean.a.UserService#bean"]
        );
    }

    #[test]
    fn record_types_are_indexed() {
        let text = "package a;\nrecord Point(int x, int y) {\n    public int sum() { return x + y; }\n}\n";
        let model = parse_java(text);
        assert_eq!(model.types[0].name, "Point");
        assert_eq!(model.types[0].methods.len(), 1);
        assert_eq!(model.types[0].methods[0].name, "sum");
    }

    #[test]
    fn sealed_class_permits_is_not_a_parent() {
        let text = "package a;\nsealed class Base permits A, B {}\nfinal class A extends Base {}\nfinal class B extends Base {}\n";
        let model = parse_java(text);
        assert!(model.types[0].parents.is_empty());
        assert_eq!(parent_names(&model.types[1].parents), ["Base"]);
    }

    #[test]
    fn interface_static_private_and_default_methods() {
        let text = "package a;\ninterface Base {\n    static void main(String[] args) {}\n    private void helper() {}\n    default void run() {}\n}\n";
        let (_, _, edges) = index("Base.java", text);
        let lines = |prefix: &str| -> Vec<u32> {
            edges
                .markers
                .iter()
                .filter(|a| a.key.starts_with(prefix))
                .map(|a| a.range.start.line)
                .collect()
        };
        assert_eq!(lines("all."), [4]);
    }

    #[test]
    fn enum_abstract_methods_are_indexed() {
        let text = "package a;\nenum E {\n    A { void run() {} };\n    abstract void run();\n}\n";
        let model = parse_java(text);
        assert_eq!(model.types[0].methods.len(), 1);
        assert_eq!(model.types[0].methods[0].name, "run");
    }

    #[test]
    fn annotation_array_values_do_not_break_method_parsing() {
        let text = "package a;\nclass Demo {\n    @Foo({1, 2})\n    public void run() {}\n}\n";
        let model = parse_java(text);
        assert_eq!(model.types[0].methods.len(), 1);
        assert_eq!(model.types[0].methods[0].name, "run");
    }

    #[test]
    fn this_and_super_calls_are_not_receivers() {
        let text = "package a;\nclass Demo {\n    void go() { this.save(); super.save(); }\n}\n";
        let (_, _, edges) = index("Demo.java", text);
        assert!(
            edges.references.is_empty(),
            "{:?}",
            edges.references.iter().map(|a| &a.key).collect::<Vec<_>>()
        );
    }

    #[test]
    fn generic_method_type_variables_match_across_packages() {
        let base = "package a;\ninterface Base { <T> T find(T id); }\n";
        let child = "package b;\nclass Child implements a.Base {\n    public <T> T find(T id) { return null; }\n}\n";
        let files = [index("a/Base.java", base), index("b/Child.java", child)];
        assert_eq!(
            resolvable_markers(&files, "b/Child.java", "find"),
            ["super.a.Base#find(T)", "super.a.Base#find(#0)"]
        );
        assert_eq!(
            resolvable_markers(&files, "a/Base.java", "find"),
            ["all.a.Base#find(T)", "all.a.Base#find(#0)"]
        );
    }

    #[test]
    fn wildcard_parameter_types_match() {
        let base = "package a;\nimport java.util.*;\ninterface Base { void save(List<?> values); }\n";
        let child = "package b;\nimport java.util.*;\nclass Child implements a.Base {\n    public void save(List<?> values) {}\n}\n";
        let files = [index("a/Base.java", base), index("b/Child.java", child)];
        assert_eq!(
            resolvable_markers(&files, "b/Child.java", "save"),
            ["super.a.Base#save(java.util.List)"]
        );
    }

    #[test]
    fn qualified_nested_parameter_types_match() {
        let base = "package a;\nclass Outer { static class Inner {} }\ninterface Base { void save(Outer.Inner value); }\n";
        let child = "package b;\nclass Child implements a.Base {\n    public void save(a.Outer.Inner value) {}\n}\n";
        let files = [index("a/Base.java", base), index("b/Child.java", child)];
        assert_eq!(
            resolvable_markers(&files, "b/Child.java", "save"),
            ["super.a.Base#save(a.Outer.Inner)"]
        );
    }

    #[test]
    fn static_nested_class_methods_are_not_indexed() {
        let text = "package a;\nclass Outer {\n    static class Inner {\n        void run() {}\n    }\n}\n";
        let (_, _, edges) = index("Outer.java", text);
        assert!(
            !edges.definitions.iter().any(|a| a.key.contains("#run(")),
            "{:?}",
            edges.definitions.iter().map(|a| &a.key).collect::<Vec<_>>()
        );
    }

    #[test]
    fn anonymous_class_field_does_not_swallow_later_methods() {
        let text = "package a;\nclass Demo {\n    Runnable r = new Runnable() {\n        public void run() {}\n    };\n    void go() {}\n}\n";
        let model = parse_java(text);
        assert_eq!(model.types[0].methods.len(), 1, "{:?}", model.types[0].methods);
        assert_eq!(model.types[0].methods[0].name, "go");
    }

    #[test]
    fn multiple_annotations_and_final_field_are_indexed() {
        let service = "package a;\n@Service\nclass UserService {}\n";
        let demo = "package a;\nclass Demo {\n    @Autowired\n    @Deprecated\n    final UserService service;\n}\n";
        let files = [index("UserService.java", service), index("Demo.java", demo)];
        assert_eq!(
            marker_targets(&files, "Demo.java", "service"),
            [where_is("UserService.java", service, "UserService")]
        );
    }

    #[test]
    fn dotted_annotation_name_is_recognized() {
        let service = "package a;\n@Service\nclass UserService {}\n";
        let demo = "package a;\nclass Demo {\n    @org.springframework.beans.factory.annotation.Autowired\n    UserService service;\n}\n";
        let files = [index("UserService.java", service), index("Demo.java", demo)];
        assert_eq!(
            marker_targets(&files, "Demo.java", "service"),
            [where_is("UserService.java", service, "UserService")]
        );
    }

    #[test]
    fn multiple_wildcard_imports_are_order_independent() {
        let base = "package api;\nimport java.util.*;\nimport java.io.*;\npublic interface Base { void save(List<String> values); }\n";
        let child = "package impl;\nimport java.io.*;\nimport java.util.*;\npublic class Child implements api.Base {\n    @Override public void save(List<String> values) {}\n}\n";
        let files = [index("api/Base.java", base), index("impl/Child.java", child)];
        // java.io 没有 List，两边都必须是 java.util.List，与导入顺序无关。
        assert_eq!(
            resolvable_markers(&files, "impl/Child.java", "save"),
            ["super.api.Base#save(java.util.List)"]
        );
        assert_eq!(
            resolvable_markers(&files, "api/Base.java", "save"),
            ["all.api.Base#save(java.util.List)"]
        );
    }

    #[test]
    fn explicit_import_in_parent_matches_child_wildcards() {
        let base = "package api;\nimport java.util.List;\nimport java.io.*;\npublic interface Base { void save(List<String> values); }\n";
        let child = "package impl;\nimport java.io.*;\nimport java.util.*;\npublic class Child implements api.Base {\n    public void save(List<String> values) {}\n}\n";
        let files = [index("api/Base.java", base), index("impl/Child.java", child)];
        assert_eq!(
            resolvable_markers(&files, "impl/Child.java", "save"),
            ["super.api.Base#save(java.util.List)"]
        );
        assert_eq!(
            resolvable_markers(&files, "api/Base.java", "save"),
            ["all.api.Base#save(java.util.List)"]
        );
    }

    #[test]
    fn wildcard_imports_do_not_mix_unrelated_overloads() {
        let base = "package api;\nimport java.util.*;\nimport java.io.*;\npublic interface Base { void save(List<String> values); void save(int count); }\n";
        let child = "package impl;\nimport java.io.*;\nimport java.util.*;\npublic class Child implements api.Base {\n    public void save(List<String> values) {}\n    public void save(int count) {}\n}\n";
        let files = [index("api/Base.java", base), index("impl/Child.java", child)];
        assert_eq!(
            targets(&files, "impl/Child.java", "super.api.Base#save(java.util.List)"),
            [where_is("api/Base.java", base, "save")]
        );
        let int_target = targets(&files, "impl/Child.java", "super.api.Base#save(int)");
        assert_eq!(int_target.len(), 1);
        assert!(int_target[0].starts_with("api/Base.java:3:"), "{int_target:?}");
        assert_ne!(
            int_target,
            targets(&files, "impl/Child.java", "super.api.Base#save(java.util.List)")
        );
        let down = resolvable_markers(&files, "api/Base.java", "save");
        assert_eq!(down, ["all.api.Base#save(java.util.List)", "all.api.Base#save(int)"]);
    }

    #[test]
    fn multiple_type_bounds_match() {
        let base = "package a;\ninterface Base { <T extends Number & Comparable<T>> void save(T value); }\n";
        let child = "package a;\nclass Child implements Base {\n    public <T extends Number & Comparable<T>> void save(T value) {}\n}\n";
        let files = [index("a/Base.java", base), index("a/Child.java", child)];
        assert_eq!(
            resolvable_markers(&files, "a/Child.java", "save"),
            ["super.a.Base#save(T)", "super.a.Base#save(#0)"]
        );
        assert_eq!(
            resolvable_markers(&files, "a/Base.java", "save"),
            ["all.a.Base#save(T)", "all.a.Base#save(#0)"]
        );
    }

    #[test]
    fn annotated_parameter_types_match() {
        let base = "package a;\ninterface Base { void save(@Deprecated String value); }\n";
        let child = "package a;\nclass Child implements Base {\n    public void save(@Deprecated final String value) {}\n}\n";
        let files = [index("a/Base.java", base), index("a/Child.java", child)];
        assert_eq!(
            resolvable_markers(&files, "a/Child.java", "save"),
            ["super.a.Base#save(java.lang.String)"]
        );
        assert_eq!(
            resolvable_markers(&files, "a/Base.java", "save"),
            ["all.a.Base#save(java.lang.String)"]
        );
    }

    #[test]
    fn generic_array_parameters_match() {
        let base = "package a;\nimport java.util.*;\ninterface Base { void save(List<String>[] values); }\n";
        let child = "package a;\nimport java.util.*;\nclass Child implements Base {\n    public void save(List<String>[] values) {}\n}\n";
        let files = [index("a/Base.java", base), index("a/Child.java", child)];
        assert_eq!(
            resolvable_markers(&files, "a/Child.java", "save"),
            ["super.a.Base#save(java.util.List[])"]
        );
        assert_eq!(
            resolvable_markers(&files, "a/Base.java", "save"),
            ["all.a.Base#save(java.util.List[])"]
        );
    }

    #[test]
    fn qualified_generic_parent_matches() {
        let base = "package a;\nimport java.util.*;\ninterface Base<T> { void save(T value); }\n";
        let child = "package b;\nimport java.util.*;\nclass Child implements a.Base<String> {\n    public void save(String value) {}\n}\n";
        let files = [index("a/Base.java", base), index("b/Child.java", child)];
        assert_eq!(
            resolvable_markers(&files, "b/Child.java", "save"),
            ["super.a.Base#save($0)"]
        );
        assert_eq!(
            resolvable_markers(&files, "a/Base.java", "save"),
            ["all.a.Base#save($0)"]
        );
    }

    #[test]
    fn wildcard_bounds_match() {
        let base = "package a;\nimport java.util.*;\ninterface Base { void save(List<? extends Number> values); }\n";
        let child = "package a;\nimport java.util.*;\nclass Child implements Base {\n    public void save(List<? extends Number> values) {}\n}\n";
        let files = [index("a/Base.java", base), index("a/Child.java", child)];
        assert_eq!(
            resolvable_markers(&files, "a/Child.java", "save"),
            ["super.a.Base#save(java.util.List)"]
        );
        assert_eq!(
            resolvable_markers(&files, "a/Base.java", "save"),
            ["all.a.Base#save(java.util.List)"]
        );
    }

    #[test]
    fn recursive_generic_bound_matches() {
        let base = "package a;\ninterface Base<T extends Base<T>> { void save(T value); }\n";
        let child = "package a;\nclass Child implements Base<Child> {\n    public void save(Child value) {}\n}\n";
        let files = [index("a/Base.java", base), index("a/Child.java", child)];
        assert_eq!(
            resolvable_markers(&files, "a/Child.java", "save"),
            ["super.a.Base#save($0)"]
        );
        assert_eq!(
            resolvable_markers(&files, "a/Base.java", "save"),
            ["all.a.Base#save($0)"]
        );
    }

    #[test]
    fn raw_parent_does_not_guess_positions() {
        let base = "package a;\nimport java.util.*;\ninterface Base<T> { void save(T value); }\n";
        let child = "package a;\nimport java.util.*;\nclass Child implements Base {\n    public void save(Object value) {}\n}\n";
        let files = [index("a/Base.java", base), index("a/Child.java", child)];
        // 与作者既有测试一致：raw 父类不猜测类型实参的位置。
        assert!(resolvable_markers(&files, "a/Child.java", "save").is_empty());
    }

    #[test]
    fn record_compact_constructor_is_not_a_method() {
        let text = "package a;\nrecord R(int x) {\n    R {\n        if (x < 0) throw new IllegalArgumentException();\n    }\n}\n";
        let model = parse_java(text);
        assert_eq!(model.types[0].name, "R");
        assert!(model.types[0].methods.is_empty(), "{:?}", model.types[0].methods);
    }

    #[test]
    fn multiple_top_level_types_are_indexed() {
        let text = "package a;\nclass A {}\nclass B {\n    void run() {}\n}\n";
        let model = parse_java(text);
        assert_eq!(model.types.len(), 2);
        assert_eq!(model.types[1].methods[0].name, "run");
    }

    #[test]
    fn enum_with_fields_and_constructor_is_indexed() {
        let text = "package a;\nenum E {\n    A(1), B(2);\n    private final int code;\n    E(int code) { this.code = code; }\n    public int getCode() { return code; }\n}\n";
        let model = parse_java(text);
        assert_eq!(model.types[0].methods.len(), 1);
        assert_eq!(model.types[0].methods[0].name, "getCode");
    }

    #[test]
    fn static_method_import_is_not_a_type() {
        let text = "package a;\nimport static java.util.Collections.emptyList;\nclass Demo {\n    void go() { emptyList(); }\n}\n";
        let model = parse_java(text);
        assert!(model.imports.is_empty());
        assert!(model.on_demand.is_empty());
    }

    #[test]
    fn nested_annotation_arguments_are_skipped() {
        let text = "package a;\nclass Demo {\n    @Foo(@Bar(1))\n    public void run() {}\n}\n";
        let model = parse_java(text);
        assert_eq!(model.types[0].methods.len(), 1);
        assert_eq!(model.types[0].methods[0].name, "run");
    }

    #[test]
    fn qualified_permits_clause_is_not_a_parent() {
        let text = "package a;\nsealed class Base permits a.A, a.B {}\nfinal class A extends Base {}\nfinal class B extends Base {}\n";
        let model = parse_java(text);
        assert!(model.types[0].parents.is_empty());
        assert_eq!(parent_names(&model.types[1].parents), ["Base"]);
    }

    #[test]
    fn annotation_string_with_paren_does_not_break_method() {
        let text = "package a;\nclass Demo {\n    @Foo(regexp = \")\")\n    public void run() {}\n}\n";
        let model = parse_java(text);
        assert_eq!(model.types[0].methods.len(), 1, "{:?}", model.types[0].methods);
        assert_eq!(model.types[0].methods[0].name, "run");
    }

    #[test]
    fn annotation_string_with_brace_does_not_break_method() {
        let text = "package a;\nclass Demo {\n    @Foo(pattern = \"{\")\n    public void run() {}\n}\n";
        let model = parse_java(text);
        assert_eq!(model.types[0].methods.len(), 1, "{:?}", model.types[0].methods);
        assert_eq!(model.types[0].methods[0].name, "run");
    }

    #[test]
    fn char_literal_with_paren_does_not_break_method() {
        let text = "package a;\nclass Demo {\n    char c = ')';\n    void run() {}\n}\n";
        let model = parse_java(text);
        assert_eq!(model.types[0].methods.len(), 1, "{:?}", model.types[0].methods);
        assert_eq!(model.types[0].methods[0].name, "run");
    }

    #[test]
    fn array_initializer_field_does_not_break_method() {
        let text = "package a;\nclass Demo {\n    int[] values = {1, 2, 3};\n    void run() {}\n}\n";
        let model = parse_java(text);
        assert_eq!(model.types[0].methods.len(), 1, "{:?}", model.types[0].methods);
        assert_eq!(model.types[0].methods[0].name, "run");
    }

    #[test]
    fn annotation_element_with_default_is_not_a_method() {
        let text = "package a;\n@interface Foo {\n    String value() default \"x\";\n}\n";
        let model = parse_java(text);
        // 注解元素不参与方法重写关系，不索引。
        assert!(model.types[0].methods.is_empty(), "{:?}", model.types[0].methods);
    }

    #[test]
    fn project_dto_with_second_wildcard_import_keeps_navigation() {
        let user = "package model;\npublic class User {}\n";
        let base = "package api;\nimport model.*;\nimport java.util.*;\npublic interface Base { void save(User value); }\n";
        let child = "package impl;\nimport model.User;\npublic class Child implements api.Base {\n    public void save(User value) {}\n}\n";
        let files = [
            index("model/User.java", user),
            index("api/Base.java", base),
            index("impl/Child.java", child),
        ];
        // model.User 是项目类型，java.util.* 里没有；两边都必须落到 model.User。
        assert_eq!(
            resolvable_markers(&files, "impl/Child.java", "save"),
            ["super.api.Base#save(model.User)"]
        );
        assert_eq!(
            resolvable_markers(&files, "api/Base.java", "save"),
            ["all.api.Base#save(model.User)"]
        );
    }

    #[test]
    fn same_package_dto_with_unrelated_wildcard_keeps_navigation() {
        let user = "package api;\npublic class User {}\n";
        let base = "package api;\nimport java.util.*;\npublic interface Base { void save(User value); }\n";
        let child = "package impl;\nimport api.User;\npublic class Child implements api.Base {\n    @Override public void save(User value) {}\n}\n";
        let files = [
            index("api/User.java", user),
            index("api/Base.java", base),
            index("impl/Child.java", child),
        ];
        // User 在接口自己的包 api 里，java.util.* 是无关导入；两边都必须落到 api.User。
        assert_eq!(
            resolvable_markers(&files, "impl/Child.java", "save"),
            ["super.api.Base#save(api.User)"]
        );
        assert_eq!(
            resolvable_markers(&files, "api/Base.java", "save"),
            ["all.api.Base#save(api.User)"]
        );
    }

    #[test]
    fn unrelated_overload_with_wildcard_guess_is_not_linked() {
        let host = MockHost::install();
        host.add_file("/project/api/User.java", "package api;\npublic class User {}\n");
        host.add_file("/project/model/User.java", "package model;\npublic class User {}\n");
        host.add_file("/project/api/Base.java", "package api;\nimport model.*;\npublic interface Base { void save(User value); }\n");
        host.add_file("/project/impl/Child.java", "package impl;\nimport api.User;\npublic class Child implements api.Base {\n    @Override public void save(api.User value) {}\n    public void save(model.User value) {}\n}\n");
        host.set_symbols(
            "/project",
            vec![SymbolInfo {
                name: "User".into(),
                kind: "class".into(),
                container: None,
                location: Location { path: "/project/api/User.java".into(), range: Range::default() },
            }],
        );
        let base = "package api;\nimport model.*;\npublic interface Base { void save(User value); }\n";
        let child = "package impl;\nimport api.User;\npublic class Child implements api.Base {\n    @Override public void save(api.User value) {}\n    public void save(model.User value) {}\n}\n";
        let e1 = Hierarchy.index(&IndexDocument {
            path: "/project/api/Base.java".into(),
            text: base.into(),
            symbols: vec![],
        });
        let e2 = Hierarchy.index(&IndexDocument {
            path: "/project/impl/Child.java".into(),
            text: child.into(),
            symbols: vec![],
        });
        let files = vec![
            ("/project/api/Base.java".to_string(), base.to_string(), e1),
            ("/project/impl/Child.java".to_string(), child.to_string(), e2),
        ];
        // 接口的 User 是同包的 api.User；model.User 重载不能把无关关系连进来。
        assert_eq!(
            resolvable_markers(&files, "/project/impl/Child.java", "save"),
            ["super.api.Base#save(api.User)"]
        );
        assert_eq!(
            resolvable_markers(&files, "/project/api/Base.java", "save"),
            ["all.api.Base#save(api.User)"]
        );
    }

    #[test]
    fn dotted_package_same_name_dto_keeps_precedence() {
        let host = MockHost::install();
        host.add_file(
            "/project/src/main/java/com/api/User.java",
            "package com.api;\npublic class User {}\n",
        );
        host.add_file(
            "/project/src/main/java/model/User.java",
            "package model;\npublic class User {}\n",
        );
        host.add_file(
            "/project/src/main/java/com/api/Base.java",
            "package com.api;\nimport model.*;\npublic interface Base { void save(User value); }\n",
        );
        host.add_file(
            "/project/src/main/java/impl/Child.java",
            "package impl;\npublic class Child implements com.api.Base {\n    @Override public void save(com.api.User value) {}\n    public void save(model.User value) {}\n}\n",
        );
        host.set_symbols(
            "/project",
            vec![SymbolInfo {
                name: "User".into(),
                kind: "class".into(),
                container: None,
                location: Location {
                    path: "/project/src/main/java/com/api/User.java".into(),
                    range: Range::default(),
                },
            }],
        );
        let base = "package com.api;\nimport model.*;\npublic interface Base { void save(User value); }\n";
        let child = "package impl;\npublic class Child implements com.api.Base {\n    @Override public void save(com.api.User value) {}\n    public void save(model.User value) {}\n}\n";
        let e1 = Hierarchy.index(&IndexDocument {
            path: "/project/src/main/java/com/api/Base.java".into(),
            text: base.into(),
            symbols: vec![],
        });
        let e2 = Hierarchy.index(&IndexDocument {
            path: "/project/src/main/java/impl/Child.java".into(),
            text: child.into(),
            symbols: vec![],
        });
        let files = vec![
            (
                "/project/src/main/java/com/api/Base.java".to_string(),
                base.to_string(),
                e1,
            ),
            (
                "/project/src/main/java/impl/Child.java".to_string(),
                child.to_string(),
                e2,
            ),
        ];
        // com.api.User 是同包类型；model.User 重载不能连进来。
        assert_eq!(
            resolvable_markers(&files, "/project/src/main/java/impl/Child.java", "save"),
            ["super.com.api.Base#save(com.api.User)"]
        );
        assert_eq!(
            resolvable_markers(&files, "/project/src/main/java/com/api/Base.java", "save"),
            ["all.com.api.Base#save(com.api.User)"]
        );
    }

    #[test]
    fn same_package_types_from_other_files_resolve() {
        let base = "package a;\ninterface Base { void save(User value); }\n";
        let child = "package a;\nclass Child implements Base {\n    public void save(User value) {}\n}\n";
        let files = [index("a/Base.java", base), index("a/Child.java", child)];
        assert_eq!(
            resolvable_markers(&files, "a/Child.java", "save"),
            ["super.a.Base#save(a.User)"]
        );
        assert_eq!(
            resolvable_markers(&files, "a/Base.java", "save"),
            ["all.a.Base#save(a.User)"]
        );
    }
}
