//! EAS 数据模型：Folder / MailHeader / Body / Attachment（DESIGN.md §3.1）。
#![allow(dead_code)]

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Folder {
    pub server_id: String,
    pub parent_id: String,
    pub display_name: String,
    pub folder_type: u8,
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
