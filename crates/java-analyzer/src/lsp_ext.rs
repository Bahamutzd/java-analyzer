//! LSP 之外的扩展请求。

use lsp_types::{Location, Position, TextDocumentIdentifier, Url, WorkspaceEdit};
use serde::{Deserialize, Serialize};

/// `java-analyzer/classFile`：按 class 文件的位置（jar / jmod / 目录 + 条目名）或类的二进制名，
/// 找到可以打开的源码文件。依赖库和 JDK 的类物化成磁盘上的文件（和跳转定义一样），
/// 工作区里的类返回它的源文件。无法物化时结果为 `null`。
pub enum ClassFile {}

impl lsp_types::request::Request for ClassFile {
    type Params = ClassFileParams;
    type Result = Option<ClassFileResult>;
    const METHOD: &'static str = "java-analyzer/classFile";
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassFileParams {
    /// jar、jmod、JDK 的 `lib/modules` 或 class 文件目录（路径或 `file:` URI）
    #[serde(default)]
    pub archive: Option<String>,
    /// 容器里的条目，例如 `com/google/common/collect/ImmutableList.class`
    #[serde(default)]
    pub entry: Option<String>,
    /// 类的二进制名，例如 `java.util.ArrayList$Itr`
    #[serde(default)]
    pub binary_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ClassFileResult {
    pub uri: Url,
}

/// `java-analyzer/sourceOrigin`：跳进依赖库 / JDK 的类时打开的缓存文件（[`ClassFile`]、跳转定义等
/// 返回的 `file://` URI）来自哪个归档的哪个条目，供编辑器在库列表里定位。不是这类文件时为 `null`。
pub enum SourceOrigin {}

impl lsp_types::request::Request for SourceOrigin {
    type Params = SourceOriginParams;
    type Result = Option<SourceOriginResult>;
    const METHOD: &'static str = "java-analyzer/sourceOrigin";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceOriginParams {
    pub uri: Url,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceOriginResult {
    /// 文件内容所在的归档：源码包（sources jar、JDK 的 `src.zip`），没有源码时是类所在的 jar 或目录
    pub archive: Url,
    /// 归档里的条目，例如 `java.base/java/util/ArrayList.java`、`org/demo/Bar.class`
    pub entry: String,
    /// `archive` 是源码包时，对应的二进制 jar
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_archive: Option<Url>,
    /// 文件是由类文件生成的桩代码
    pub decompiled: bool,
}

/// `java-analyzer/attachSources`：给依赖库的 jar 挂上源码包（编辑器里下载了源码、或者用户手动选了
/// 源码包之后）。已经生成的桩文件就地换成源码，之后的跳转打开源码；挂上的源码包在重新导入工程后保留。
pub enum AttachSources {}

impl lsp_types::request::Request for AttachSources {
    type Params = AttachSourcesParams;
    type Result = AttachSourcesResult;
    const METHOD: &'static str = "java-analyzer/attachSources";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachSourcesParams {
    /// 类所在的 jar（路径或 `file:` URI）
    pub archive: String,
    /// 源码包（sources jar 或 zip）；不给时在本地找 jar 旁边的 `-sources.jar`（不下载）
    #[serde(default)]
    pub sources: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachSourcesResult {
    /// 找到了源码包并挂上了
    pub attached: bool,
    /// 挂上的源码包
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Url>,
}

/// `java-analyzer/springBeanMarkers`：一个已打开文件里的全部 Spring 注入关系，两个方向一次给出，
/// 供编辑器画行侧图标（不用每个注入点各发一次 `textDocument/implementation`）。
pub enum SpringBeanMarkers {}

impl lsp_types::request::Request for SpringBeanMarkers {
    type Params = SpringBeanMarkersParams;
    type Result = SpringBeanMarkersResult;
    const METHOD: &'static str = "java-analyzer/springBeanMarkers";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpringBeanMarkersParams {
    pub text_document: lsp_types::TextDocumentIdentifier,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SpringBeanMarkersResult {
    pub markers: Vec<SpringBeanMarker>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SpringBeanMarker {
    /// 字段名、形参名、类名或 `@Bean` 方法名
    pub range: lsp_types::Range,
    pub name: String,
    pub direction: SpringBeanDirection,
    pub targets: Vec<SpringBeanTarget>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SpringBeanDirection {
    ToBean,
    ToInjectionPoint,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SpringBeanTarget {
    pub location: lsp_types::Location,
    pub label: String,
    pub resolution: SpringBeanResolution,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SpringBeanResolution {
    Resolved,
    Candidate,
}

/// `java-analyzer/springBeanMarkersChanged`：服务器应用了 Java 或构建文件的修改、或导入完成后发出，
/// 客户端重新请求可见文件的标记。只发给在 `capabilities.experimental` 里声明了它的客户端。
pub enum SpringBeanMarkersChanged {}

impl lsp_types::notification::Notification for SpringBeanMarkersChanged {
    type Params = serde_json::Value;
    const METHOD: &'static str = "java-analyzer/springBeanMarkersChanged";
}

/// 对话框驱动的提取接口：`Info` 返回候选名、包和成员，`extractInterface` 返回编辑和问题。
/// 服务器不保存状态：`Edit` 必须由当前文档内容重新计算，不依赖 `Info` 被调用过。
pub enum ExtractInterfaceInfo {}
pub enum ExtractInterface {}

impl lsp_types::request::Request for ExtractInterfaceInfo {
    type Params = ExtractInterfaceInfoParams;
    type Result = Option<ExtractInterfaceInfoResult>;
    const METHOD: &'static str = "java-analyzer/extractInterfaceInfo";
}

impl lsp_types::request::Request for ExtractInterface {
    type Params = ExtractInterfaceParams;
    type Result = ExtractInterfaceResult;
    const METHOD: &'static str = "java-analyzer/extractInterface";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractInterfaceInfoParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractInterfaceInfoResult {
    /// 建议的接口名
    pub interface_name: String,
    pub members: Vec<ExtractInterfaceMember>,
    /// 可以放置新接口的包，当前包排在最前。
    pub packages: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractInterfaceMember {
    pub name: String,
    pub type_name: String,
    /// 方法的参数类型。
    pub parameters: Option<Vec<String>>,
    /// Info 返回、Edit 原样传回的成员标识：方法名加形参类型，如 `put(String,int)`。
    pub handle_identifier: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractInterfaceParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
    pub name: String,
    /// 不设置时为类所在的包；目前也只能是这个包
    #[serde(default)]
    pub package: Option<String>,
    /// 空表示全部成员。
    #[serde(default)]
    pub members: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractInterfaceResult {
    pub edit: Option<WorkspaceEdit>,
    pub problems: Vec<RefactorProblem>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RefactorProblem {
    pub severity: RefactorSeverity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RefactorSeverity {
    Error,
    Warning,
}

/// 对话框驱动的修改签名：`Info` 返回当前签名，`changeSignature` 返回编辑和问题。
/// 服务器不保存状态：`Edit` 必须由当前文档内容重新计算，不依赖 `Info` 被调用过。
pub enum ChangeSignatureInfo {}
pub enum ChangeSignature {}

impl lsp_types::request::Request for ChangeSignatureInfo {
    type Params = ChangeSignatureInfoParams;
    type Result = Option<ChangeSignatureInfoResult>;
    const METHOD: &'static str = "java-analyzer/changeSignatureInfo";
}

impl lsp_types::request::Request for ChangeSignature {
    type Params = ChangeSignatureParams;
    type Result = ChangeSignatureResult;
    const METHOD: &'static str = "java-analyzer/changeSignature";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSignatureInfoParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSignatureInfoResult {
    pub is_constructor: bool,
    /// `public`、`protected`、`private`，包内可见时为空
    pub modifier: String,
    /// 构造器为空
    pub return_type: String,
    pub method_name: String,
    pub parameters: Vec<ChangeSignatureParameter>,
    pub exceptions: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSignatureParameter {
    pub name: String,
    /// 类型原文；可变参数以 `...` 结尾
    #[serde(rename = "type")]
    pub type_name: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSignatureParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
    #[serde(default)]
    pub is_constructor: bool,
    pub modifier: String,
    pub return_type: String,
    pub method_name: String,
    pub parameters: Vec<ChangeSignatureParameterEdit>,
    #[serde(default)]
    pub exceptions: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSignatureParameterEdit {
    pub name: String,
    #[serde(rename = "type")]
    pub type_name: String,
    /// 只有新增的形参需要：调用处传入的默认实参
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSignatureResult {
    pub edit: Option<WorkspaceEdit>,
    pub problems: Vec<RefactorProblem>,
}

/// 对话框驱动的 Pull Members Up / Push Members Down。`Info` 返回类、目标成员和可去的位置；
/// `pullUp` / `pushDown` 按当前文本重新计算，服务器不保存状态。
pub enum PullUpInfo {}
pub enum PullUp {}
pub enum PushDownInfo {}
pub enum PushDown {}

impl lsp_types::request::Request for PullUpInfo {
    type Params = HierarchyInfoParams;
    type Result = Option<HierarchyInfoResult>;
    const METHOD: &'static str = "java-analyzer/pullUpInfo";
}

impl lsp_types::request::Request for PullUp {
    type Params = HierarchyEditParams;
    type Result = HierarchyResult;
    const METHOD: &'static str = "java-analyzer/pullUp";
}

impl lsp_types::request::Request for PushDownInfo {
    type Params = HierarchyInfoParams;
    type Result = Option<HierarchyInfoResult>;
    const METHOD: &'static str = "java-analyzer/pushDownInfo";
}

impl lsp_types::request::Request for PushDown {
    type Params = HierarchyEditParams;
    type Result = HierarchyResult;
    const METHOD: &'static str = "java-analyzer/pushDown";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HierarchyInfoParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HierarchyInfoResult {
    pub class_name: String,
    pub targets: Vec<HierarchyTargetResult>,
    pub members: Vec<HierarchyMemberResult>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HierarchyTargetResult {
    pub id: String,
    pub name: String,
    pub qualified_name: String,
    pub interface: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HierarchyMemberKind {
    Field,
    Method,
    Type,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HierarchyMemberResult {
    pub id: String,
    pub label: String,
    pub kind: HierarchyMemberKind,
    pub selected: bool,
    pub abstractable: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HierarchyEditParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
    /// pullUp 的目标；pushDown 忽略。
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub members: Vec<HierarchyChoice>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HierarchyChoice {
    pub id: String,
    #[serde(default)]
    pub make_abstract: bool,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HierarchyResult {
    pub edit: Option<WorkspaceEdit>,
    pub problems: Vec<RefactorProblem>,
}
