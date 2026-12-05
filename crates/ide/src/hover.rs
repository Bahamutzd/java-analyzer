//! 悬停：注解 + 签名 + 所在位置 + Javadoc + 覆写的方法 + 所在模块或库。

use base_db::{workspace, Db, FileKind};
use hir::{class_data, ClassOrigin, Definition, MethodId, Semantics};
use ide_db::{javadoc::javadoc_to_markdown, render::definition_signature};
use syntax::{
    algo::pick_ident_token,
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode,
};

use crate::{
    navigation::{definition_at, position_file, super_methods},
    FilePosition, RangeInfo,
};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HoverResult {
    /// Java 签名（不带 Markdown 围栏）
    pub signature: String,
    /// 所在的类 / 包（点分）
    pub container: Option<String>,
    /// 已转成 Markdown 的文档
    pub docs: Option<String>,
    /// 声明上的注解，按源码写法压成一行（`@Transactional(rollbackFor = Exception.class)`）
    pub annotations: Vec<String>,
    /// 签名下面的注释行，例如枚举常量的序数
    pub notes: Vec<String>,
    /// 方法覆写 / 实现的父类型方法（Markdown）
    pub supers: Vec<String>,
    /// 定义所在的模块或依赖库（Markdown）
    pub origin: Option<String>,
}

impl HoverResult {
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        if let Some(container) = &self.container {
            out.push_str(&format!("*{container}*\n\n"));
        }
        if !self.signature.is_empty() {
            out.push_str("```java\n");
            for annotation in &self.annotations {
                out.push_str(annotation);
                out.push('\n');
            }
            out.push_str(&self.signature);
            for note in &self.notes {
                out.push('\n');
                out.push_str(note);
            }
            out.push_str("\n```");
        }
        let docs = self
            .docs
            .iter()
            .cloned()
            .chain((!self.supers.is_empty()).then(|| self.supers.join("\n\n")))
            .reduce(|a, b| format!("{a}\n\n{b}"));
        for section in docs.iter().chain(self.origin.iter()) {
            out.push_str("\n\n---\n\n");
            out.push_str(section);
        }
        out
    }
}

/// 定义自己的文档；方法没有文档时沿覆写链向上找。
fn docs_of(db: &dyn Db, def: &Definition) -> Option<String> {
    if let Some(raw) = def.doc_comment(db) {
        let markdown = javadoc_to_markdown(&raw);
        if !markdown.is_empty() {
            return Some(markdown);
        }
    }
    if let Definition::Method(method) = def {
        return inherited_docs(db, *method);
    }
    None
}

fn inherited_docs(db: &dyn Db, method: MethodId) -> Option<String> {
    super_methods(db, method).into_iter().find_map(|sup| {
        let raw = Definition::Method(sup).doc_comment(db)?;
        let markdown = javadoc_to_markdown(&raw);
        (!markdown.is_empty()).then_some(markdown)
    })
}

pub(crate) fn hover_for_definition(db: &dyn Db, def: &Definition) -> HoverResult {
    let container = match def {
        Definition::Class(class) => {
            let name = class.binary_name(db);
            name.rfind(['/', '$'])
                .map(|idx| name[..idx].replace(['/', '$'], "."))
        }
        Definition::Field(_) | Definition::Method(_) => def.container_class().map(|class| {
            // 匿名类没有名字，显示成 `<anonymous Runnable>`
            let anonymous =
                class_data(db, class).is_some_and(|d| d.flags.contains(hir::Modifiers::ANONYMOUS));
            if anonymous {
                hir::Ty::class(class).display(db)
            } else {
                class.qualified_name(db)
            }
        }),
        _ => None,
    };
    let mut signature = definition_signature(db, def);
    // 常量变量带上值：`static final int MAX = 100`
    let constant = match def {
        Definition::Field(field) => hir::field_constant(db, *field),
        Definition::Local(local) => hir::local_constant(db, local),
        _ => None,
    };
    if let Some(constant) = constant.filter(|_| !signature.is_empty()) {
        signature.push_str(" = ");
        signature.push_str(&constant.render());
    }
    if let Definition::Method(method) = def {
        // 注解元素等没有类数据时签名为空，退回名字
        if signature.is_empty() {
            signature = class_data(db, method.class)
                .and_then(|d| {
                    d.methods
                        .get(method.idx as usize)
                        .map(|m| m.name.to_string())
                })
                .unwrap_or_default();
        }
    }
    let decl = decl_node(db, def);
    if let Some(decl) = &decl {
        match decl.kind() {
            // 枚举常量带上构造参数：`Color RED("#f00") {...}`
            SyntaxKind::ENUM_CONSTANT => {
                let constant = ast::EnumConstant::cast(decl.clone());
                if let Some(args) = constant.as_ref().and_then(|c| c.arg_list()) {
                    signature.push_str(&one_line(args.syntax()));
                }
                if constant.and_then(|c| c.body()).is_some() {
                    signature.push_str(" {...}");
                }
            }
            // 注解元素带上默认值：`String value() default ""`
            SyntaxKind::METHOD_DECL => {
                let default = decl
                    .children()
                    .find(|n| n.kind() == SyntaxKind::DEFAULT_VALUE);
                if let Some(default) = default {
                    signature.push(' ');
                    signature.push_str(&one_line(&default));
                }
            }
            _ => {}
        }
    }
    let notes = match def {
        Definition::Field(field) => enum_ordinal(db, *field)
            .map(|ordinal| {
                base_db::tr!(
                    "// 枚举常量序数：{ordinal}",
                    "// Enum constant ordinal: {ordinal}"
                )
            })
            .into_iter()
            .collect(),
        _ => Vec::new(),
    };
    HoverResult {
        signature,
        container,
        docs: docs_of(db, def),
        annotations: decl.as_ref().map(annotations_of).unwrap_or_default(),
        notes,
        supers: match def {
            Definition::Method(method) => super_lines(db, *method),
            _ => Vec::new(),
        },
        origin: origin_of(db, def),
    }
}

/// 类、字段、方法在源码里的声明节点：类和方法是 `*_DECL`，字段是 `VARIABLE_DECLARATOR`、
/// `ENUM_CONSTANT` 或记录组件的 `PARAM`。Lombok 生成的成员等指向别的声明时返回 `None`。
fn decl_node(db: &dyn Db, def: &Definition) -> Option<SyntaxNode> {
    let kinds: &[SyntaxKind] = match def {
        Definition::Class(_) => &[
            SyntaxKind::CLASS_DECL,
            SyntaxKind::INTERFACE_DECL,
            SyntaxKind::ENUM_DECL,
            SyntaxKind::RECORD_DECL,
            SyntaxKind::ANNOTATION_TYPE_DECL,
        ],
        Definition::Field(_) => &[
            SyntaxKind::VARIABLE_DECLARATOR,
            SyntaxKind::ENUM_CONSTANT,
            SyntaxKind::PARAM,
        ],
        Definition::Method(_) => &[SyntaxKind::METHOD_DECL, SyntaxKind::CONSTRUCTOR_DECL],
        _ => return None,
    };
    let source = def.source(db)?;
    let root = base_db::parse(db, source.file).syntax_node();
    // 没有初始值的字段、没有参数的枚举常量和里面的 NAME 范围相同，要跳过 NAME
    root.covering_element(source.full_range)
        .ancestors()
        .filter(|n| n.text_range() == source.full_range)
        .find(|n| n.kind() != SyntaxKind::NAME)
        .filter(|n| kinds.contains(&n.kind()))
}

/// 声明上的注解。字段的注解写在外层 `FIELD_DECL` 的修饰符里，枚举常量的注解直接是它的子节点。
fn annotations_of(decl: &SyntaxNode) -> Vec<String> {
    let owner = match decl.kind() {
        SyntaxKind::VARIABLE_DECLARATOR => match decl.parent() {
            Some(parent) => parent,
            None => return Vec::new(),
        },
        _ => decl.clone(),
    };
    owner
        .children()
        .flat_map(|child| match child.kind() {
            SyntaxKind::MODIFIER_LIST => child
                .children()
                .filter(|n| n.kind() == SyntaxKind::ANNOTATION)
                .collect(),
            SyntaxKind::ANNOTATION => vec![child],
            _ => Vec::new(),
        })
        .map(|annotation| one_line(&annotation))
        .collect()
}

/// 源码片段压成一行：去掉注释，空白（含换行）合成一个空格，括号内侧和逗号前不留空格。
fn one_line(node: &SyntaxNode) -> String {
    let mut out = String::new();
    let mut gap = false;
    for token in node
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
    {
        if token.kind().is_trivia() {
            gap = !out.is_empty();
            continue;
        }
        let text = token.text();
        if gap && !out.ends_with(['(', '[', '{']) && !text.starts_with([')', ']', '}', ',']) {
            out.push(' ');
        }
        gap = false;
        out.push_str(text);
    }
    out
}

/// 枚举常量是第几个常量（从 0 开始）。
fn enum_ordinal(db: &dyn Db, field: hir::FieldId) -> Option<usize> {
    let data = class_data(db, field.class)?;
    if !data.fields.get(field.idx as usize)?.is_enum_constant() {
        return None;
    }
    Some(
        data.fields[..field.idx as usize]
            .iter()
            .filter(|f| f.is_enum_constant())
            .count(),
    )
}

/// 方法覆写的父类方法（最近的一个）和实现的接口方法，与 Javadoc 的 Overrides / Specified by 相同。
fn super_lines(db: &dyn Db, method: MethodId) -> Vec<String> {
    let mut overrides = None;
    let mut specified = Vec::new();
    for sup in super_methods(db, method) {
        let Some(data) = class_data(db, sup.class) else {
            continue;
        };
        let Some(name) = data
            .methods
            .get(sup.idx as usize)
            .map(|m| m.name.to_string())
        else {
            continue;
        };
        let class = data.name.to_string();
        if data.is_interface() {
            let line = base_db::tr!(
                "指定者：`{class}` 中的 `{name}`",
                "Specified by: `{name}` in `{class}`"
            );
            if !specified.contains(&line) {
                specified.push(line);
            }
        } else if overrides.is_none() {
            overrides = Some(base_db::tr!(
                "覆盖：`{class}` 中的 `{name}`",
                "Overrides: `{name}` in `{class}`"
            ));
        }
    }
    overrides.into_iter().chain(specified).collect()
}

/// 定义所在的模块、依赖库（`group:artifact:version`）或 JDK。
fn origin_of(db: &dyn Db, def: &Definition) -> Option<String> {
    let class = match def {
        Definition::Class(class) => *class,
        Definition::Field(_) | Definition::Method(_) => def.container_class()?,
        _ => return None,
    };
    let ws = workspace(db);
    let project = ws.project(db);
    match hir::class_origin(db, class)? {
        ClassOrigin::Source { file, .. } => match ws.files(db).get(file.file_id(db))?.kind {
            FileKind::Workspace {
                module: Some(module),
                ..
            } => {
                let name = &project.modules.get(module.0 as usize)?.name;
                Some(base_db::tr!("模块：`{name}`", "Module: `{name}`"))
            }
            _ => None,
        },
        ClassOrigin::Binary { container } => {
            let path = ws.class_path(db).container_path_at(container as usize)?;
            if let Some(library) = project.library_by_jar(path) {
                let name = &library.name;
                return Some(base_db::tr!("库：`{name}`", "Library: `{name}`"));
            }
            if let Some(jdk) = project
                .jdk
                .as_ref()
                .filter(|jdk| path.starts_with(&jdk.home))
            {
                return Some(format!("JDK {}", jdk.version));
            }
            let name = path.file_name()?.to_string_lossy();
            Some(base_db::tr!("库：`{name}`", "Library: `{name}`"))
        }
    }
}

/// 光标在方法调用的名字上时，代入接收者的类型实参（`Map<String, Integer>` 上的 `get` 返回
/// `Integer`）和从调用结果反推出来的方法类型参数之后的签名。
fn instantiated_signature(
    db: &dyn Db,
    file: base_db::SourceFile,
    offset: syntax::TextSize,
    method: MethodId,
) -> Option<String> {
    let sema = Semantics::new(db);
    let root = base_db::parse(db, file).syntax_node();
    let token = pick_ident_token(&root, offset)?;
    let name_ref = ast::NameRef::cast(token.parent()?)?;
    let call = ast::MethodCall::cast(name_ref.syntax().parent()?)?;
    if call.name_ref().as_ref() != Some(&name_ref) {
        return None;
    }
    let arg_list = call.arg_list()?;
    let body = sema.body_of(file, call.syntax())?;
    let result = hir::infer(db, body);
    let info = result.call_info(arg_list.syntax().text_range())?;
    let candidate = info
        .candidates
        .iter()
        .find(|c| info.chosen == Some(c.id) && c.id == method)?;
    let mut subst = candidate.subst.clone();
    let sig = hir::method_sig(db, method);
    let mut all_bound = sig.n_type_params == 0;
    if sig.n_type_params > 0 {
        if let Some(actual) = result.type_of(call.syntax().text_range()) {
            let declared = sig.ret.subst(&subst);
            bind_method_params(&declared, actual, method, &mut subst);
            all_bound = (0..sig.n_type_params).all(|idx| {
                subst.contains(hir::TypeParamId {
                    owner: hir::GenericOwner::Method(method),
                    idx,
                })
            });
        }
    }
    let rendered = ide_db::render::method_signature(db, method, &subst);
    if subst.is_empty() {
        return None;
    }
    // 方法的类型参数都定下来了：不再显示 `<R>` 这样的声明
    if all_bound && sig.n_type_params > 0 {
        let decl = ide_db::render::type_params_decl(
            db,
            hir::GenericOwner::Method(method),
            sig.n_type_params as usize,
        );
        return Some(rendered.replacen(&format!("{decl} "), "", 1));
    }
    Some(rendered)
}

/// 把声明的返回类型和调用结果的类型对齐，记下方法自己的类型参数对应的实际类型。
fn bind_method_params(
    declared: &hir::Ty,
    actual: &hir::Ty,
    method: MethodId,
    out: &mut hir::Subst,
) {
    use hir::Ty;
    match (declared, actual) {
        (Ty::TypeParam(id), actual)
            if id.owner == hir::GenericOwner::Method(method)
                && !actual.contains_unknown()
                && !out.contains(*id) =>
        {
            out.insert(*id, actual.clone());
        }
        (Ty::Class(a, a_args), Ty::Class(b, b_args)) if a == b && a_args.len() == b_args.len() => {
            for (d, x) in a_args.iter().zip(b_args.iter()) {
                bind_method_params(d, x, method, out);
            }
        }
        (Ty::Array(d), Ty::Array(x)) => bind_method_params(d, x, method, out),
        _ => {}
    }
}

pub(crate) fn hover(db: &dyn Db, position: FilePosition) -> Option<RangeInfo<HoverResult>> {
    let file = position_file(db, position)?;
    if let Some((placeholder, module)) =
        ide_db::spring::property_reference_at(db, file, position.offset)
    {
        let found = ide_db::spring::matching_properties(db, module, &placeholder.key);
        if found.is_empty() {
            return None;
        }
        let signature = found
            .iter()
            .map(|p| format!("{} = {}", p.key, p.value))
            .collect::<Vec<_>>()
            .join("\n");
        let mut files: Vec<String> = found.iter().map(|p| p.file_name.to_string()).collect();
        files.dedup();
        return Some(RangeInfo {
            range: placeholder.key_range,
            info: HoverResult {
                signature,
                container: Some(files.join(", ")),
                docs: None,
                ..Default::default()
            },
        });
    }
    if let Some((range, def)) = definition_at(db, file, position.offset) {
        let mut info = hover_for_definition(db, &def);
        // 调用处：签名换成代入了接收者和推断出的类型实参之后的样子，声明的签名放在下面
        if let Definition::Method(method) = def {
            if let Some(instantiated) = instantiated_signature(db, file, position.offset, method)
                .filter(|s| *s != info.signature)
            {
                let declared = std::mem::replace(&mut info.signature, instantiated);
                let line = base_db::tr!("声明：`{declared}`", "Declared as `{declared}`");
                info.docs = Some(match info.docs.take() {
                    Some(docs) => format!("{line}\n\n{docs}"),
                    None => line,
                });
            }
        }
        // Web 端点：服务端方法的路由，客户端方法匹配的服务端方法
        // Spring Bean：注入点收到的 Bean，Bean 定义的名字
        let extra = crate::endpoints::hover_lines(db, &def)
            .into_iter()
            .chain(crate::beans::hover_lines(db, &def))
            .reduce(|a, b| format!("{a}\n\n{b}"));
        if let Some(lines) = extra {
            info.docs = Some(match info.docs.take() {
                Some(docs) => format!("{lines}\n\n---\n\n{docs}"),
                None => lines,
            });
        }
        return Some(RangeInfo { range, info });
    }

    // 不在名字上：显示光标下最内层表达式的类型（字面量、`this`、括号表达式 …）
    let sema = Semantics::new(db);
    let root = base_db::parse(db, file).syntax_node();
    let token = pick_ident_token(&root, position.offset)?;
    if token.kind().is_trivia() {
        return None;
    }
    let expr = token.parent_ancestors().find_map(ast::Expr::cast)?;
    // 只对 token 直接所属的表达式给出类型，避免在运算符上显示整个大表达式的类型
    if token.parent().as_ref() != Some(expr.syntax()) {
        return None;
    }
    let ty = sema
        .type_of_expr(file, &expr)
        .filter(|ty| !ty.is_unknown())?;
    Some(RangeInfo {
        range: expr.syntax().text_range(),
        info: HoverResult {
            signature: ty.display(db),
            container: None,
            docs: None,
            ..Default::default()
        },
    })
}
