//! EAS 数据模型：Folder / MailHeader / Body / Attachment（DESIGN.md §3.1）。
#![allow(dead_code)]

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Folder {
    pub server_id: String,
    pub parent_id: String,
    pub display_name: String,
    pub folder_type: u8,
}

impl Folder {
    /// 文件夹类型的可读名称（见 [`folder_type_name`]）。
    pub fn type_name(&self) -> String {
        folder_type_name(self.folder_type)
    }
}

/// EAS `FolderHierarchy.Type` → 可读名称（DESIGN.md §4.3）。
///
/// 未收录类型返回 `Type(n)`，不 panic。
pub fn folder_type_name(folder_type: u8) -> String {
    match folder_type {
        1 => "通用".to_string(),
        2 => "收件箱".to_string(),
        3 => "草稿箱".to_string(),
        4 => "已删除".to_string(),
        5 => "已发送".to_string(),
        6 => "发件箱".to_string(),
        7 => "任务".to_string(),
        8 => "日历".to_string(),
        9 => "联系人".to_string(),
        10 => "便笺".to_string(),
        11 => "日志".to_string(),
        12 => "垃圾邮件".to_string(),
        other => format!("Type({other})"),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Body {
    pub body_type: u8,
    pub estimated_data_size: u32,
    pub truncated: bool,
    pub data: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attachment {
    pub display_name: Option<String>,
    pub file_reference: String,
    pub estimated_data_size: Option<u32>,
    pub is_inline: bool,
    pub method: Option<u32>,
    pub content_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailHeader {
    pub server_id: String,
    pub subject: Option<String>,
    pub from: Option<String>,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub date_received: Option<String>,
    pub read: bool,
    pub importance: u8,
    pub message_class: Option<String>,
    pub body: Option<Body>,
    pub attachments: Vec<Attachment>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_type_names_cover_common_types() {
        assert_eq!(folder_type_name(2), "收件箱");
        assert_eq!(folder_type_name(3), "草稿箱");
        assert_eq!(folder_type_name(4), "已删除");
        assert_eq!(folder_type_name(5), "已发送");
        assert_eq!(folder_type_name(8), "日历");
        assert_eq!(folder_type_name(9), "联系人");
        assert_eq!(folder_type_name(12), "垃圾邮件");
        assert_eq!(folder_type_name(99), "Type(99)");
        assert_eq!(folder_type_name(0), "Type(0)");

        let folder = Folder {
            folder_type: 2,
            ..Folder::default()
        };
        assert_eq!(folder.type_name(), "收件箱");
    }
}
