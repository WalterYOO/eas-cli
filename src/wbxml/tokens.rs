//! MS-ASWBXML codepage token 表。
//!
//! 数值抄录自 `pyactivesync/_codepages.py`（已按官方 MS-ASWBXML 规范与实测核对）。
//! token 值均 <= 0x3F；编码时与内容位 `0x40` 组合。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenDef {
    pub token: u8,
    pub name: &'static str,
}

const fn t(token: u8, name: &'static str) -> TokenDef {
    TokenDef { token, name }
}

pub const PAGE_AIRSYNC: u8 = 0;
pub const PAGE_CONTACTS: u8 = 1;
pub const PAGE_EMAIL: u8 = 2;
pub const PAGE_MOVE: u8 = 5;
pub const PAGE_ITEM_ESTIMATE: u8 = 6;
pub const PAGE_FOLDER_HIERARCHY: u8 = 7;
pub const PAGE_TASKS: u8 = 9;
pub const PAGE_RESOLVE_RECIPIENTS: u8 = 10;
pub const PAGE_PING: u8 = 13;
pub const PAGE_PROVISION: u8 = 14;
pub const PAGE_SEARCH: u8 = 15;
pub const PAGE_GAL: u8 = 16;
pub const PAGE_AIRSYNC_BASE: u8 = 17;
pub const PAGE_SETTINGS: u8 = 18;
pub const PAGE_ITEM_OPERATIONS: u8 = 20;
pub const PAGE_COMPOSE_MAIL: u8 = 21;
pub const PAGE_FIND: u8 = 25;

const AIRSYNC: &[TokenDef] = &[
    t(0x05, "Sync"),
    t(0x06, "Responses"),
    t(0x07, "Add"),
    t(0x08, "Change"),
    t(0x09, "Delete"),
    t(0x0A, "Fetch"),
    t(0x0B, "SyncKey"),
    t(0x0C, "ClientId"),
    t(0x0D, "ServerId"),
    t(0x0E, "Status"),
    t(0x0F, "Collection"),
    t(0x10, "Class"),
    t(0x11, "Version"),
    t(0x12, "CollectionId"),
    t(0x13, "GetChanges"),
    t(0x14, "MoreAvailable"),
    t(0x15, "WindowSize"),
    t(0x16, "Commands"),
    t(0x17, "Options"),
    t(0x18, "FilterType"),
    t(0x19, "Truncation"),
    t(0x1B, "Conflict"),
    t(0x1C, "Collections"),
    t(0x1D, "ApplicationData"),
    t(0x1E, "DeletesAsMoves"),
    t(0x20, "Supported"),
    t(0x21, "SoftDelete"),
    t(0x22, "MIMESupport"),
    t(0x23, "MIMETruncation"),
    t(0x24, "Wait"),
    t(0x25, "Limit"),
    t(0x26, "Partial"),
    t(0x28, "MaxItems"),
    t(0x29, "HeartbeatInterval"),
];

const CONTACTS: &[TokenDef] = &[
    t(0x05, "Anniversary"),
    t(0x06, "AssistantName"),
    t(0x07, "AssistantPhoneNumber"),
    t(0x08, "Birthday"),
    t(0x0C, "Business2PhoneNumber"),
    t(0x0D, "BusinessAddressCity"),
    t(0x0E, "BusinessAddressCountry"),
    t(0x0F, "BusinessAddressPostalCode"),
    t(0x10, "BusinessAddressState"),
    t(0x11, "BusinessAddressStreet"),
    t(0x12, "BusinessFaxNumber"),
    t(0x13, "BusinessPhoneNumber"),
    t(0x14, "CarPhoneNumber"),
    t(0x15, "Categories"),
    t(0x16, "Category"),
    t(0x19, "CompanyName"),
    t(0x1A, "Department"),
    t(0x1B, "Email1Address"),
    t(0x1C, "Email2Address"),
    t(0x1D, "Email3Address"),
    t(0x1E, "FileAs"),
    t(0x1F, "FirstName"),
    t(0x20, "Home2PhoneNumber"),
    t(0x21, "HomeAddressCity"),
    t(0x22, "HomeAddressCountry"),
    t(0x23, "HomeAddressPostalCode"),
    t(0x24, "HomeAddressState"),
    t(0x25, "HomeAddressStreet"),
    t(0x26, "HomeFaxNumber"),
    t(0x27, "HomePhoneNumber"),
    t(0x28, "JobTitle"),
    t(0x29, "LastName"),
    t(0x2A, "MiddleName"),
    t(0x2B, "MobilePhoneNumber"),
    t(0x2C, "OfficeLocation"),
    t(0x2D, "OtherAddressCity"),
    t(0x2E, "OtherAddressCountry"),
    t(0x2F, "OtherAddressPostalCode"),
    t(0x30, "OtherAddressState"),
    t(0x31, "OtherAddressStreet"),
    t(0x32, "PagerNumber"),
    t(0x33, "RadioPhoneNumber"),
    t(0x34, "Spouse"),
    t(0x35, "Suffix"),
    t(0x36, "Title"),
    t(0x37, "WebPage"),
];

const EMAIL: &[TokenDef] = &[
    t(0x0F, "DateReceived"),
    t(0x11, "DisplayTo"),
    t(0x12, "Importance"),
    t(0x13, "MessageClass"),
    t(0x14, "Subject"),
    t(0x15, "Read"),
    t(0x16, "To"),
    t(0x17, "Cc"),
    t(0x18, "From"),
    t(0x19, "ReplyTo"),
    t(0x1B, "Categories"),
    t(0x1C, "Category"),
    t(0x39, "InternetCPID"),
    t(0x3A, "Flag"),
    t(0x3B, "Status"),
    t(0x3C, "ContentClass"),
    t(0x3D, "FlagType"),
    t(0x3E, "CompleteTime"),
];

const TASKS: &[TokenDef] = &[
    t(0x0B, "DateCompleted"),
    t(0x0C, "DueDate"),
    t(0x0D, "UtcDueDate"),
    t(0x1B, "ReminderSet"),
    t(0x1C, "ReminderTime"),
    t(0x1E, "StartDate"),
    t(0x1F, "UtcStartDate"),
    t(0x20, "Subject"),
    t(0x22, "OrdinalDate"),
];

const MOVE: &[TokenDef] = &[
    t(0x05, "MoveItems"),
    t(0x06, "Move"),
    t(0x07, "SrcMsgId"),
    t(0x08, "SrcFldId"),
    t(0x09, "DstFldId"),
    t(0x0A, "Response"),
    t(0x0B, "Status"),
    t(0x0C, "DstMsgId"),
];

const ITEM_ESTIMATE: &[TokenDef] = &[
    t(0x05, "GetItemEstimate"),
    t(0x07, "Collections"),
    t(0x08, "Collection"),
    t(0x0A, "CollectionId"),
    t(0x0C, "Estimate"),
    t(0x0D, "Response"),
    t(0x0E, "Status"),
];

const FOLDER_HIERARCHY: &[TokenDef] = &[
    t(0x07, "DisplayName"),
    t(0x08, "ServerId"),
    t(0x09, "ParentId"),
    t(0x0A, "Type"),
    t(0x0B, "Response"),
    t(0x0C, "Status"),
    t(0x0E, "Changes"),
    t(0x0F, "Add"),
    t(0x10, "Delete"),
    t(0x11, "Update"),
    t(0x12, "SyncKey"),
    t(0x13, "FolderCreate"),
    t(0x14, "FolderDelete"),
    t(0x15, "FolderUpdate"),
    t(0x16, "FolderSync"),
    t(0x17, "Count"),
];

const PROVISION: &[TokenDef] = &[
    t(0x05, "Provision"),
    t(0x06, "Policies"),
    t(0x07, "Policy"),
    t(0x08, "PolicyType"),
    t(0x09, "PolicyKey"),
    t(0x0A, "Data"),
    t(0x0B, "Status"),
    t(0x0C, "RemoteWipe"),
    t(0x0D, "EASProvisionDoc"),
];

const PING: &[TokenDef] = &[
    t(0x05, "Ping"),
    t(0x06, "AutdState"),
    t(0x07, "Status"),
    t(0x08, "HeartbeatInterval"),
    t(0x09, "Folders"),
    t(0x0A, "Folder"),
    t(0x0B, "Id"),
    t(0x0C, "Class"),
    t(0x0D, "MaxFolders"),
];

const AIRSYNC_BASE: &[TokenDef] = &[
    t(0x05, "BodyPreference"),
    t(0x06, "Type"),
    t(0x07, "TruncationSize"),
    t(0x08, "AllOrNone"),
    t(0x0A, "Body"),
    t(0x0B, "Data"),
    t(0x0C, "EstimatedDataSize"),
    t(0x0D, "Truncated"),
    t(0x0E, "Attachments"),
    t(0x0F, "Attachment"),
    t(0x10, "DisplayName"),
    t(0x11, "FileReference"),
    t(0x12, "Method"),
    t(0x13, "ContentId"),
    t(0x14, "ContentLocation"),
    t(0x15, "IsInline"),
    t(0x16, "NativeBodyType"),
    t(0x17, "ContentType"),
    t(0x18, "Preview"),
];

const SETTINGS: &[TokenDef] = &[
    t(0x05, "Settings"),
    t(0x06, "Status"),
    t(0x07, "Get"),
    t(0x08, "Set"),
    t(0x09, "Oof"),
    t(0x0A, "OofState"),
    t(0x0B, "StartTime"),
    t(0x0C, "EndTime"),
    t(0x0D, "OofMessage"),
    t(0x0E, "AppliesToInternal"),
    t(0x0F, "AppliesToExternalKnown"),
    t(0x10, "AppliesToExternalUnknown"),
    t(0x11, "Enabled"),
    t(0x12, "ReplyMessage"),
    t(0x13, "BodyType"),
    t(0x16, "DeviceInformation"),
    t(0x17, "Model"),
    t(0x18, "IMEI"),
    t(0x19, "FriendlyName"),
    t(0x1A, "OS"),
    t(0x1B, "OSLanguage"),
    t(0x1C, "PhoneNumber"),
    t(0x20, "UserAgent"),
];

const ITEM_OPERATIONS: &[TokenDef] = &[
    t(0x05, "ItemOperations"),
    t(0x06, "Fetch"),
    t(0x07, "Store"),
    t(0x08, "Options"),
    t(0x09, "Range"),
    t(0x0A, "Total"),
    t(0x0B, "Properties"),
    t(0x0C, "Data"),
    t(0x0D, "Status"),
    t(0x0E, "Response"),
    t(0x0F, "Version"),
    t(0x10, "Schema"),
    t(0x11, "Part"),
];

const COMPOSE_MAIL: &[TokenDef] = &[
    t(0x05, "SendMail"),
    t(0x06, "SmartForward"),
    t(0x07, "SmartReply"),
    t(0x08, "SaveInSentItems"),
    t(0x09, "ReplaceMime"),
    t(0x0B, "Source"),
    t(0x0C, "FolderId"),
    t(0x0D, "ItemId"),
    t(0x0E, "LongId"),
    t(0x0F, "InstanceId"),
    t(0x10, "MIME"),
    t(0x11, "ClientId"),
    t(0x12, "Status"),
    t(0x13, "AccountId"),
];

const RESOLVE_RECIPIENTS: &[TokenDef] = &[
    t(0x05, "ResolveRecipients"),
    t(0x06, "Response"),
    t(0x07, "Status"),
    t(0x08, "Type"),
    t(0x09, "Recipient"),
    t(0x0A, "DisplayName"),
    t(0x0B, "EmailAddress"),
    t(0x0C, "Certificates"),
    t(0x0D, "Certificate"),
    t(0x0E, "MiniCertificate"),
    t(0x0F, "Options"),
    t(0x10, "To"),
    t(0x11, "CertificateRetrieval"),
    t(0x12, "RecipientCount"),
    t(0x13, "MaxCertificates"),
    t(0x14, "MaxAmbiguousRecipients"),
    t(0x15, "CertificateCount"),
];

const SEARCH: &[TokenDef] = &[
    t(0x05, "Search"),
    t(0x07, "Store"),
    t(0x08, "Name"),
    t(0x09, "Query"),
    t(0x0A, "Options"),
    t(0x0B, "Range"),
    t(0x0C, "Status"),
    t(0x0D, "Response"),
    t(0x0E, "Result"),
    t(0x0F, "Properties"),
    t(0x10, "Total"),
    t(0x11, "EqualTo"),
    t(0x12, "Value"),
    t(0x13, "And"),
    t(0x14, "Or"),
    t(0x15, "FreeText"),
    t(0x17, "DeepTraversal"),
    t(0x18, "LongId"),
    t(0x19, "RebuildResults"),
    t(0x1B, "GreaterThan"),
];

const GAL: &[TokenDef] = &[
    t(0x05, "DisplayName"),
    t(0x06, "Phone"),
    t(0x07, "Office"),
    t(0x08, "Title"),
    t(0x09, "Company"),
    t(0x0A, "Alias"),
    t(0x0B, "FirstName"),
    t(0x0C, "LastName"),
    t(0x0D, "HomePhone"),
    t(0x0E, "MobilePhone"),
    t(0x0F, "EmailAddress"),
];

const FIND: &[TokenDef] = &[
    t(0x05, "Find"),
    t(0x06, "SearchId"),
    t(0x07, "ExecuteSearch"),
    t(0x08, "MailBoxSearchCriterion"),
    t(0x09, "Query"),
    t(0x0A, "Status"),
    t(0x0B, "FreeText"),
    t(0x0C, "Options"),
    t(0x0D, "Range"),
    t(0x0E, "DeepTraversal"),
    t(0x11, "Response"),
    t(0x12, "Result"),
    t(0x13, "Properties"),
    t(0x14, "Preview"),
    t(0x15, "HasAttachments"),
    t(0x16, "Total"),
    t(0x17, "DisplayCc"),
    t(0x18, "DisplayBcc"),
    t(0x19, "GALSearchCriterion"),
    t(0x1A, "MaxPictures"),
    t(0x1B, "MaxSize"),
    t(0x1C, "Picture"),
];

#[cfg(test)]
const PAGES: &[(u8, &str)] = &[
    (PAGE_AIRSYNC, "AirSync"),
    (PAGE_CONTACTS, "Contacts"),
    (PAGE_EMAIL, "Email"),
    (PAGE_MOVE, "Move"),
    (PAGE_ITEM_ESTIMATE, "ItemEstimate"),
    (PAGE_FOLDER_HIERARCHY, "FolderHierarchy"),
    (PAGE_TASKS, "Tasks"),
    (PAGE_RESOLVE_RECIPIENTS, "ResolveRecipients"),
    (PAGE_PING, "Ping"),
    (PAGE_PROVISION, "Provision"),
    (PAGE_SEARCH, "Search"),
    (PAGE_GAL, "GAL"),
    (PAGE_AIRSYNC_BASE, "AirSyncBase"),
    (PAGE_SETTINGS, "Settings"),
    (PAGE_ITEM_OPERATIONS, "ItemOperations"),
    (PAGE_COMPOSE_MAIL, "ComposeMail"),
    (PAGE_FIND, "Find"),
];

fn table(page: u8) -> Option<&'static [TokenDef]> {
    match page {
        PAGE_AIRSYNC => Some(AIRSYNC),
        PAGE_CONTACTS => Some(CONTACTS),
        PAGE_EMAIL => Some(EMAIL),
        PAGE_MOVE => Some(MOVE),
        PAGE_ITEM_ESTIMATE => Some(ITEM_ESTIMATE),
        PAGE_FOLDER_HIERARCHY => Some(FOLDER_HIERARCHY),
        PAGE_TASKS => Some(TASKS),
        PAGE_RESOLVE_RECIPIENTS => Some(RESOLVE_RECIPIENTS),
        PAGE_PING => Some(PING),
        PAGE_PROVISION => Some(PROVISION),
        PAGE_SEARCH => Some(SEARCH),
        PAGE_GAL => Some(GAL),
        PAGE_AIRSYNC_BASE => Some(AIRSYNC_BASE),
        PAGE_SETTINGS => Some(SETTINGS),
        PAGE_ITEM_OPERATIONS => Some(ITEM_OPERATIONS),
        PAGE_COMPOSE_MAIL => Some(COMPOSE_MAIL),
        PAGE_FIND => Some(FIND),
        _ => None,
    }
}

/// token 名 → token 值。
pub fn lookup(page: u8, name: &str) -> Option<u8> {
    table(page)?
        .iter()
        .find(|def| def.name == name)
        .map(|def| def.token)
}

/// token 值（自动忽略内容位）→ token 名；未知页/token 返回 `None`。
pub fn name_for(page: u8, token: u8) -> Option<&'static str> {
    let token = token & 0x3F;
    table(page)?
        .iter()
        .find(|def| def.token == token)
        .map(|def| def.name)
}

/// codepage 名 → page 号。
#[cfg(test)]
pub fn page_number(name: &str) -> Option<u8> {
    PAGES
        .iter()
        .find(|(_, page_name)| *page_name == name)
        .map(|(page, _)| *page)
}

/// page 号 → codepage 名。
#[cfg(test)]
pub fn page_name(page: u8) -> Option<&'static str> {
    PAGES
        .iter()
        .find(|(page_number, _)| *page_number == page)
        .map(|(_, name)| *name)
}
