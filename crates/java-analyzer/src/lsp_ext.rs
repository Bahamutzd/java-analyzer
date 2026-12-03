//! LSP 之外的扩展请求。

use lsp_types::Url;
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
