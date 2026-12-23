use super::tokens::*;
use super::{
    decode, decode_strict, encode, mb_uint, WbxmlError, WbxmlNode, WbxmlValue, WbxmlWriter,
    MAX_DEPTH, WBXML_HEADER,
};

fn folder_fixture() -> &'static [u8] {
    include_bytes!("../../tests/fixtures/foldersync_raw.wbxml")
}

fn text_of<'a>(node: &'a WbxmlNode, page: u8, name: &str) -> Option<&'a str> {
    node.find(page, name).and_then(|n| n.text_value())
}

#[test]
fn decodes_foldersync_fixture() {
    let nodes = decode(folder_fixture()).expect("decode foldersync fixture");
    assert_eq!(nodes.len(), 1);
    let root = &nodes[0];
    assert_eq!(root.page, PAGE_FOLDER_HIERARCHY);
    assert_eq!(root.name, Some("FolderSync"));
    assert_eq!(text_of(root, PAGE_FOLDER_HIERARCHY, "Status"), Some("1"));
    assert_eq!(text_of(root, PAGE_FOLDER_HIERARCHY, "SyncKey"), Some("1"));

    let changes = root
        .find(PAGE_FOLDER_HIERARCHY, "Changes")
        .expect("Changes node");
    assert_eq!(text_of(changes, PAGE_FOLDER_HIERARCHY, "Count"), Some("7"));

    let adds = changes.find_all(PAGE_FOLDER_HIERARCHY, "Add");
    assert_eq!(adds.len(), 7);

    let expected = [
        ("1", "0", "收件箱", "2"),
        ("2", "0", "草稿箱", "3"),
        ("3", "0", "已发送", "5"),
        ("4", "0", "已删除", "4"),
        ("5", "0", "垃圾邮件", "12"),
        ("Contact:DEFAULT", "0", "CONTACTS", "9"),
        ("Event:DEFAULT", "0", "CALENDAR", "8"),
    ];
    for (add, (id, parent, name, folder_type)) in adds.into_iter().zip(expected) {
        assert_eq!(text_of(add, PAGE_FOLDER_HIERARCHY, "ServerId"), Some(id));
        assert_eq!(
            text_of(add, PAGE_FOLDER_HIERARCHY, "ParentId"),
            Some(parent)
        );
        assert_eq!(
            text_of(add, PAGE_FOLDER_HIERARCHY, "DisplayName"),
            Some(name)
        );
        assert_eq!(
            text_of(add, PAGE_FOLDER_HIERARCHY, "Type"),
            Some(folder_type)
        );
    }
}

#[test]
fn decodes_sync_bootstrap_fixture() {
    let raw = include_bytes!("../../tests/fixtures/sync_bootstrap.wbxml");
    let nodes = decode(raw).expect("decode sync_bootstrap fixture");
    let root = nodes.first().expect("root node");
    assert_eq!(root.page, PAGE_AIRSYNC);
    assert_eq!(root.name, Some("Sync"));

    let collection = root
        .find(PAGE_AIRSYNC, "Collection")
        .expect("Collection node");
    assert_eq!(text_of(collection, PAGE_AIRSYNC, "SyncKey"), Some("1"));
    assert_eq!(text_of(collection, PAGE_AIRSYNC, "CollectionId"), Some("1"));
    assert_eq!(text_of(collection, PAGE_AIRSYNC, "Status"), Some("1"));
}

#[test]
fn decodes_synthetic_sync_response() {
    let sync = WbxmlNode::with_children(
        PAGE_AIRSYNC,
        "Sync",
        vec![
            WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", "2"),
            WbxmlNode::with_children(
                PAGE_AIRSYNC,
                "Collections",
                vec![WbxmlNode::with_children(
                    PAGE_AIRSYNC,
                    "Collection",
                    vec![
                        WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", "2"),
                        WbxmlNode::text(PAGE_AIRSYNC, "CollectionId", "1"),
                        WbxmlNode::text(PAGE_AIRSYNC, "Status", "1"),
                        WbxmlNode::with_children(
                            PAGE_AIRSYNC,
                            "Commands",
                            vec![WbxmlNode::with_children(
                                PAGE_AIRSYNC,
                                "Add",
                                vec![
                                    WbxmlNode::text(PAGE_AIRSYNC, "ServerId", "1:abc"),
                                    WbxmlNode::with_children(
                                        PAGE_AIRSYNC,
                                        "ApplicationData",
                                        vec![
                                            WbxmlNode::text(PAGE_EMAIL, "Subject", "示例主题"),
                                            WbxmlNode::text(
                                                PAGE_EMAIL,
                                                "From",
                                                "Alice <alice@example.com>",
                                            ),
                                            WbxmlNode::text(PAGE_EMAIL, "To", "foo@example.com"),
                                            WbxmlNode::text(
                                                PAGE_EMAIL,
                                                "DateReceived",
                                                "2026-12-22T01:02:03.000Z",
                                            ),
                                            WbxmlNode::text(PAGE_EMAIL, "Read", "0"),
                                            WbxmlNode::text(PAGE_EMAIL, "Importance", "1"),
                                            WbxmlNode::text(PAGE_EMAIL, "MessageClass", "IPM.Note"),
                                            WbxmlNode::with_children(
                                                PAGE_AIRSYNC_BASE,
                                                "Body",
                                                vec![
                                                    WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "1"),
                                                    WbxmlNode::text(
                                                        PAGE_AIRSYNC_BASE,
                                                        "EstimatedDataSize",
                                                        "15",
                                                    ),
                                                    WbxmlNode::text(
                                                        PAGE_AIRSYNC_BASE,
                                                        "Truncated",
                                                        "0",
                                                    ),
                                                    WbxmlNode::text(
                                                        PAGE_AIRSYNC_BASE,
                                                        "Data",
                                                        "Hello, example!",
                                                    ),
                                                ],
                                            ),
                                            WbxmlNode::with_children(
                                                PAGE_AIRSYNC_BASE,
                                                "Attachments",
                                                vec![WbxmlNode::with_children(
                                                    PAGE_AIRSYNC_BASE,
                                                    "Attachment",
                                                    vec![
                                                        WbxmlNode::text(
                                                            PAGE_AIRSYNC_BASE,
                                                            "DisplayName",
                                                            "note.txt",
                                                        ),
                                                        WbxmlNode::text(
                                                            PAGE_AIRSYNC_BASE,
                                                            "FileReference",
                                                            "1:abc:1",
                                                        ),
                                                        WbxmlNode::text(
                                                            PAGE_AIRSYNC_BASE,
                                                            "EstimatedDataSize",
                                                            "12",
                                                        ),
                                                        WbxmlNode::text(
                                                            PAGE_AIRSYNC_BASE,
                                                            "IsInline",
                                                            "0",
                                                        ),
                                                        WbxmlNode::text(
                                                            PAGE_AIRSYNC_BASE,
                                                            "Method",
                                                            "1",
                                                        ),
                                                    ],
                                                )],
                                            ),
                                        ],
                                    ),
                                ],
                            )],
                        ),
                    ],
                )],
            ),
            WbxmlNode::new(PAGE_AIRSYNC, "MoreAvailable"),
        ],
    );

    let bytes = encode(&sync).expect("encode synthetic Sync response");
    let nodes = decode(&bytes).expect("decode synthetic Sync response");
    assert_eq!(nodes.len(), 1);
    let root = &nodes[0];
    assert_eq!(root.name, Some("Sync"));
    assert_eq!(text_of(root, PAGE_AIRSYNC, "SyncKey"), Some("2"));
    assert!(root.child_named(PAGE_AIRSYNC, "MoreAvailable").is_some());

    let adds = root.find_all(PAGE_AIRSYNC, "Add");
    assert_eq!(adds.len(), 1);
    let add = adds[0];
    assert_eq!(text_of(add, PAGE_EMAIL, "Subject"), Some("示例主题"));
    assert_eq!(
        text_of(add, PAGE_EMAIL, "From"),
        Some("Alice <alice@example.com>")
    );
    assert_eq!(
        text_of(add, PAGE_EMAIL, "DateReceived"),
        Some("2026-12-22T01:02:03.000Z")
    );

    let body = add.find(PAGE_AIRSYNC_BASE, "Body").expect("Body node");
    assert_eq!(text_of(body, PAGE_AIRSYNC_BASE, "Type"), Some("1"));
    assert_eq!(
        text_of(body, PAGE_AIRSYNC_BASE, "Data"),
        Some("Hello, example!")
    );

    let attachment = add
        .find(PAGE_AIRSYNC_BASE, "Attachment")
        .expect("Attachment node");
    assert_eq!(
        text_of(attachment, PAGE_AIRSYNC_BASE, "DisplayName"),
        Some("note.txt")
    );
    assert_eq!(
        text_of(attachment, PAGE_AIRSYNC_BASE, "FileReference"),
        Some("1:abc:1")
    );
    assert_eq!(
        text_of(attachment, PAGE_AIRSYNC_BASE, "EstimatedDataSize"),
        Some("12")
    );
    assert_eq!(
        text_of(attachment, PAGE_AIRSYNC_BASE, "IsInline"),
        Some("0")
    );
}

#[test]
fn decodes_synthetic_itemops_body_response() {
    let response = WbxmlNode::with_children(
        PAGE_ITEM_OPERATIONS,
        "ItemOperations",
        vec![
            WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Status", "1"),
            WbxmlNode::with_children(
                PAGE_ITEM_OPERATIONS,
                "Response",
                vec![WbxmlNode::with_children(
                    PAGE_ITEM_OPERATIONS,
                    "Fetch",
                    vec![
                        WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Status", "1"),
                        WbxmlNode::text(PAGE_AIRSYNC, "CollectionId", "1"),
                        WbxmlNode::text(PAGE_AIRSYNC, "ServerId", "1:xyz"),
                        WbxmlNode::with_children(
                            PAGE_ITEM_OPERATIONS,
                            "Properties",
                            vec![WbxmlNode::with_children(
                                PAGE_AIRSYNC_BASE,
                                "Body",
                                vec![
                                    WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "1"),
                                    WbxmlNode::text(PAGE_AIRSYNC_BASE, "EstimatedDataSize", "18"),
                                    WbxmlNode::text(
                                        PAGE_AIRSYNC_BASE,
                                        "Data",
                                        "Full body example!",
                                    ),
                                ],
                            )],
                        ),
                    ],
                )],
            ),
        ],
    );

    let bytes = encode(&response).expect("encode synthetic response");
    let nodes = decode(&bytes).expect("decode ItemOperations body response");
    let root = &nodes[0];
    assert_eq!(root.page, PAGE_ITEM_OPERATIONS);
    assert_eq!(root.name, Some("ItemOperations"));
    assert_eq!(text_of(root, PAGE_ITEM_OPERATIONS, "Status"), Some("1"));

    let fetch = root
        .find(PAGE_ITEM_OPERATIONS, "Fetch")
        .expect("Fetch node");
    assert_eq!(text_of(fetch, PAGE_ITEM_OPERATIONS, "Status"), Some("1"));
    assert_eq!(text_of(fetch, PAGE_AIRSYNC, "CollectionId"), Some("1"));
    assert_eq!(text_of(fetch, PAGE_AIRSYNC, "ServerId"), Some("1:xyz"));

    let body = fetch.find(PAGE_AIRSYNC_BASE, "Body").expect("Body node");
    assert_eq!(text_of(body, PAGE_AIRSYNC_BASE, "Type"), Some("1"));
    assert_eq!(
        text_of(body, PAGE_AIRSYNC_BASE, "EstimatedDataSize"),
        Some("18")
    );
    assert_eq!(
        text_of(body, PAGE_AIRSYNC_BASE, "Data"),
        Some("Full body example!")
    );
}

#[test]
fn decodes_synthetic_itemops_attachment_response() {
    let response = WbxmlNode::with_children(
        PAGE_ITEM_OPERATIONS,
        "ItemOperations",
        vec![
            WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Status", "1"),
            WbxmlNode::with_children(
                PAGE_ITEM_OPERATIONS,
                "Response",
                vec![WbxmlNode::with_children(
                    PAGE_ITEM_OPERATIONS,
                    "Fetch",
                    vec![
                        WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Status", "1"),
                        WbxmlNode::text(PAGE_AIRSYNC_BASE, "FileReference", "1:xyz:1"),
                        WbxmlNode::with_children(
                            PAGE_ITEM_OPERATIONS,
                            "Properties",
                            vec![
                                WbxmlNode::text(PAGE_AIRSYNC_BASE, "ContentType", "text/plain"),
                                WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Data", "DUMMY-ITEM-DATA"),
                            ],
                        ),
                    ],
                )],
            ),
        ],
    );

    let bytes = encode(&response).expect("encode synthetic response");
    let nodes = decode(&bytes).expect("decode ItemOperations attachment response");
    let root = &nodes[0];
    assert_eq!(text_of(root, PAGE_ITEM_OPERATIONS, "Status"), Some("1"));

    let fetch = root
        .find(PAGE_ITEM_OPERATIONS, "Fetch")
        .expect("Fetch node");
    assert_eq!(text_of(fetch, PAGE_ITEM_OPERATIONS, "Status"), Some("1"));
    assert_eq!(
        text_of(fetch, PAGE_AIRSYNC_BASE, "FileReference"),
        Some("1:xyz:1")
    );
    assert_eq!(
        text_of(fetch, PAGE_AIRSYNC_BASE, "ContentType"),
        Some("text/plain")
    );
    assert_eq!(
        text_of(fetch, PAGE_ITEM_OPERATIONS, "Data"),
        Some("DUMMY-ITEM-DATA")
    );
}

#[test]
fn encode_decode_roundtrip() {
    let payload: Vec<u8> = (0..200u16).map(|i| (i % 251) as u8).collect();
    let tree = WbxmlNode::with_children(
        PAGE_AIRSYNC,
        "Sync",
        vec![
            WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", "42"),
            WbxmlNode::opaque(PAGE_AIRSYNC_BASE, "Data", payload.clone()),
            WbxmlNode::text(PAGE_EMAIL, "Subject", "示例主题 😀"),
            WbxmlNode::new(PAGE_AIRSYNC, "MoreAvailable"),
            WbxmlNode::with_children(
                PAGE_AIRSYNC,
                "Collections",
                vec![WbxmlNode::with_children(
                    PAGE_AIRSYNC,
                    "Collection",
                    vec![
                        WbxmlNode::text(PAGE_EMAIL, "From", "foo@example.com"),
                        WbxmlNode::opaque(PAGE_ITEM_OPERATIONS, "Data", Vec::new()),
                    ],
                )],
            ),
        ],
    );

    let encoded = encode(&tree).expect("encode roundtrip tree");
    let decoded = decode(&encoded).expect("decode roundtrip");
    assert_eq!(decoded, vec![tree]);

    let opaque = decoded[0]
        .find(PAGE_AIRSYNC_BASE, "Data")
        .and_then(|n| n.opaque_value());
    assert_eq!(opaque, Some(payload.as_slice()));
}

#[test]
fn encodes_foldersync_request_bytes() {
    let request = WbxmlNode::with_children(
        PAGE_FOLDER_HIERARCHY,
        "FolderSync",
        vec![WbxmlNode::text(PAGE_FOLDER_HIERARCHY, "SyncKey", "0")],
    );
    let expected = vec![
        0x03, 0x01, 0x6A,
        0x00, // header: WBXML 1.3, public id 1 (0x01), UTF-8 (0x6A), strtbl len 0
        0x00, 0x07, // SWITCH_PAGE -> FolderHierarchy
        0x56, // FolderSync (0x16 | 0x40)
        0x52, // SyncKey (0x12 | 0x40)
        0x03, b'0', 0x00, // STR_I "0"
        0x01, 0x01, // END SyncKey, END FolderSync
    ];
    assert_eq!(
        encode(&request).expect("encode FolderSync request"),
        expected
    );
}

#[test]
fn mb_uint_boundaries() {
    assert_eq!(mb_uint(0), vec![0x00]);
    assert_eq!(mb_uint(1), vec![0x01]);
    assert_eq!(mb_uint(127), vec![0x7F]);
    assert_eq!(mb_uint(128), vec![0x81, 0x00]);
    assert_eq!(mb_uint(255), vec![0x81, 0x7F]);
    assert_eq!(mb_uint(16_383), vec![0xFF, 0x7F]);
    assert_eq!(mb_uint(16_384), vec![0x81, 0x80, 0x00]);
    assert_eq!(mb_uint(16_512), vec![0x81, 0x81, 0x00]);
    assert_eq!(mb_uint(0x0FFF_FFFF), vec![0xFF, 0xFF, 0xFF, 0x7F]);
}

#[test]
fn unknown_tokens_are_preserved() {
    let raw = [0x03, 0x01, 0x6A, 0x00, 0x00, 0x07, 0x3F];
    let nodes = decode(&raw).expect("decode unknown token");
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].page, 7);
    assert_eq!(nodes[0].token, 0x3F);
    assert_eq!(nodes[0].name, None);
    assert_eq!(nodes[0].value, WbxmlValue::None);

    let raw = [
        0x03, 0x01, 0x6A, 0x00, 0x00, 0x63, 0x45, 0x03, b'x', 0x00, 0x01,
    ];
    let nodes = decode(&raw).expect("decode unknown page");
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].page, 99);
    assert_eq!(nodes[0].token, 0x05);
    assert_eq!(nodes[0].name, None);
    assert_eq!(nodes[0].value, WbxmlValue::Text("x".to_string()));

    let node = WbxmlNode::from_token(99, 0x05);
    let encoded = encode(&node).expect("encode unknown token");
    let roundtripped = decode(&encoded).expect("roundtrip unknown token");
    assert_eq!(roundtripped, vec![node]);
}

#[test]
fn token_tables_cover_required_codepages() {
    for page in [
        PAGE_AIRSYNC,
        PAGE_EMAIL,
        PAGE_MOVE,
        PAGE_FOLDER_HIERARCHY,
        PAGE_AIRSYNC_BASE,
        PAGE_SETTINGS,
        PAGE_ITEM_OPERATIONS,
        PAGE_COMPOSE_MAIL,
        PAGE_PROVISION,
        PAGE_PING,
    ] {
        assert!(page_name(page).is_some(), "missing page {page}");
    }
    assert_eq!(lookup(PAGE_FOLDER_HIERARCHY, "FolderSync"), Some(0x16));
    assert_eq!(lookup(PAGE_EMAIL, "Subject"), Some(0x14));
    assert_eq!(lookup(PAGE_EMAIL, "DateReceived"), Some(0x0F));
    assert_eq!(lookup(PAGE_AIRSYNC_BASE, "FileReference"), Some(0x11));
    assert_eq!(lookup(PAGE_ITEM_OPERATIONS, "ItemOperations"), Some(0x05));
    assert_eq!(
        name_for(PAGE_FOLDER_HIERARCHY, 0x16 | 0x40),
        Some("FolderSync")
    );
    assert_eq!(page_number("FolderHierarchy"), Some(7));
    assert_eq!(name_for(99, 0x05), None);
    assert_eq!(lookup(99, "Sync"), None);
}

#[test]
fn malformed_inputs_return_errors() {
    assert_eq!(decode(&[]), Err(WbxmlError::UnexpectedEof));
    assert_eq!(
        decode(&[0x02, 0x01, 0x6A, 0x00]),
        Err(WbxmlError::UnsupportedVersion(0x02))
    );
    assert_eq!(
        decode(&[0x03, 0x01, 0x6A, 0x00, 0x01]),
        Err(WbxmlError::UnexpectedEnd)
    );
    assert_eq!(
        decode(&[0x03, 0x01, 0x6A, 0x00, 0x00, 0x07, 0x56]),
        Err(WbxmlError::UnexpectedEof)
    );
    assert_eq!(
        decode(&[0x03, 0x01, 0x6A, 0x00, 0x00, 0x07, 0x56, 0x52, 0x03, b'0']),
        Err(WbxmlError::UnterminatedString)
    );
    assert_eq!(
        decode(&[0x03, 0x01, 0x6A, 0x00, 0x00, 0x07, 0x56, 0x52, 0x03, b'0', 0x00,]),
        Err(WbxmlError::UnexpectedEof)
    );
    assert_eq!(
        decode(&[0x03, 0x01, 0x6A, 0x00, 0x03, b'x', 0x00]),
        Err(WbxmlError::UnexpectedContent)
    );
    // SWITCH_PAGE 后缺少 page 字节
    assert_eq!(
        decode(&[0x03, 0x01, 0x6A, 0x00, 0x00]),
        Err(WbxmlError::UnexpectedEof)
    );
    // OPAQUE 声明长度 5 超出剩余 3 字节
    assert_eq!(
        decode(&[0x03, 0x01, 0x6A, 0x00, 0x00, 0x11, 0x4B, 0xC3, 0x05, 0xAA, 0xBB, 0x01,]),
        Err(WbxmlError::UnexpectedEof)
    );
    // mb_uint 连续 0xFF 导致溢出
    assert_eq!(
        decode(&[0x03, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00,]),
        Err(WbxmlError::LengthOverflow)
    );
}

/// 手工构造的跨页匿名样本（非 writer 生成），布局说明见下方测试。
const FIXED_CROSS_PAGE_WBXML: &[u8] = &[
    0x03, 0x01, 0x6A, 0x00, 0x45, 0x4E, 0x03, 0x31, 0x00, 0x01, 0x4B, 0x03, 0x35, 0x00, 0x01, 0x5C,
    0x4F, 0x4B, 0x03, 0x35, 0x00, 0x01, 0x52, 0x03, 0x31, 0x00, 0x01, 0x4E, 0x03, 0x31, 0x00, 0x01,
    0x56, 0x47, 0x4D, 0x03, 0x31, 0x3A, 0x66, 0x69, 0x78, 0x65, 0x64, 0x00, 0x01, 0x5D, 0x00, 0x02,
    0x54, 0x03, 0x46, 0x69, 0x78, 0x65, 0x64, 0x20, 0x66, 0x69, 0x78, 0x74, 0x75, 0x72, 0x65, 0x20,
    0x73, 0x75, 0x62, 0x6A, 0x65, 0x63, 0x74, 0x00, 0x01, 0x58, 0x03, 0x41, 0x6C, 0x69, 0x63, 0x65,
    0x20, 0x3C, 0x61, 0x6C, 0x69, 0x63, 0x65, 0x40, 0x65, 0x78, 0x61, 0x6D, 0x70, 0x6C, 0x65, 0x2E,
    0x63, 0x6F, 0x6D, 0x3E, 0x00, 0x01, 0x4F, 0x03, 0x32, 0x30, 0x32, 0x36, 0x2D, 0x31, 0x32, 0x2D,
    0x32, 0x32, 0x54, 0x30, 0x31, 0x3A, 0x30, 0x32, 0x3A, 0x30, 0x33, 0x2E, 0x30, 0x30, 0x30, 0x5A,
    0x00, 0x01, 0x00, 0x11, 0x4A, 0x46, 0x03, 0x31, 0x00, 0x01, 0x4C, 0x03, 0x31, 0x33, 0x30, 0x00,
    0x01, 0x4B, 0xC3, 0x81, 0x02, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A,
    0x0B, 0x0C, 0x0D, 0x0E, 0x0F, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A,
    0x1B, 0x1C, 0x1D, 0x1E, 0x1F, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2A,
    0x2B, 0x2C, 0x2D, 0x2E, 0x2F, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A,
    0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A,
    0x4B, 0x4C, 0x4D, 0x4E, 0x4F, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A,
    0x5B, 0x5C, 0x5D, 0x5E, 0x5F, 0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A,
    0x6B, 0x6C, 0x6D, 0x6E, 0x6F, 0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A,
    0x7B, 0x7C, 0x7D, 0x7E, 0x7F, 0x80, 0x81, 0x01, 0x01, 0x4E, 0x4F, 0x50, 0x03, 0x66, 0x69, 0x78,
    0x65, 0x64, 0x2E, 0x62, 0x69, 0x6E, 0x00, 0x01, 0x51, 0x03, 0x31, 0x3A, 0x66, 0x69, 0x78, 0x65,
    0x64, 0x3A, 0x31, 0x00, 0x01, 0x4C, 0x03, 0x31, 0x33, 0x30, 0x00, 0x01, 0x55, 0x03, 0x30, 0x00,
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x14, 0x01,
];

#[test]
fn decodes_fixed_cross_page_fixture() {
    // 手工构造的跨页匿名样本（非 writer 生成），字节布局：
    // header 03 01 6A 00
    // 元素字节 = 页内 token | 0x40（有内容）；STR_I = 03 <UTF-8> 00。
    // AirSync(page 0): Sync 0x45
    //   Status 0x4E "1" / SyncKey 0x4B "5"
    //   Collections 0x5C / Collection 0x4F
    //     SyncKey 0x4B "5" / CollectionId 0x52 "1" / Status 0x4E "1"
    //     Commands 0x56 / Add 0x47 / ServerId 0x4D "1:fixed"
    //     ApplicationData 0x5D
    //       SWITCH_PAGE 02 (Email): Subject 0x54 / From 0x58 / DateReceived 0x4F
    //       SWITCH_PAGE 11 (17 AirSyncBase):
    //         Body 0x4A { Type 0x46, EstimatedDataSize 0x4C,
    //                     Data 0x4B = OPAQUE 0xC3 len 81 02 (130) + 130 bytes }
    //         Attachments 0x4E / Attachment 0x4F
    //           { DisplayName 0x50, FileReference 0x51, EstimatedDataSize 0x4C,
    //             IsInline 0x55 }
    //   SWITCH_PAGE 00 (AirSync): MoreAvailable 0x14（无 0x40）
    // 各内容元素以 END 0x01 结束。
    let raw = FIXED_CROSS_PAGE_WBXML;
    let nodes = decode(raw).expect("decode fixed cross-page fixture");
    assert_eq!(nodes.len(), 1);
    let root = &nodes[0];
    assert_eq!(root.page, PAGE_AIRSYNC);
    assert_eq!(root.name, Some("Sync"));
    assert_eq!(text_of(root, PAGE_AIRSYNC, "SyncKey"), Some("5"));
    assert!(root.child_named(PAGE_AIRSYNC, "MoreAvailable").is_some());

    let add = root.find(PAGE_AIRSYNC, "Add").expect("Add node");
    assert_eq!(text_of(add, PAGE_AIRSYNC, "ServerId"), Some("1:fixed"));
    assert_eq!(
        text_of(add, PAGE_EMAIL, "Subject"),
        Some("Fixed fixture subject")
    );
    assert_eq!(
        text_of(add, PAGE_EMAIL, "From"),
        Some("Alice <alice@example.com>")
    );
    assert_eq!(
        text_of(add, PAGE_EMAIL, "DateReceived"),
        Some("2026-12-22T01:02:03.000Z")
    );

    let body = add.find(PAGE_AIRSYNC_BASE, "Body").expect("Body node");
    assert_eq!(text_of(body, PAGE_AIRSYNC_BASE, "Type"), Some("1"));
    assert_eq!(
        text_of(body, PAGE_AIRSYNC_BASE, "EstimatedDataSize"),
        Some("130")
    );
    let data_node = body.find(PAGE_AIRSYNC_BASE, "Data").expect("Data node");
    let expected_payload: Vec<u8> = (0u16..130).map(|i| i as u8).collect();
    assert_eq!(data_node.opaque_value(), Some(expected_payload.as_slice()));

    let attachment = add
        .find(PAGE_AIRSYNC_BASE, "Attachment")
        .expect("Attachment node");
    assert_eq!(
        text_of(attachment, PAGE_AIRSYNC_BASE, "DisplayName"),
        Some("fixed.bin")
    );
    assert_eq!(
        text_of(attachment, PAGE_AIRSYNC_BASE, "FileReference"),
        Some("1:fixed:1")
    );
    assert_eq!(
        text_of(attachment, PAGE_AIRSYNC_BASE, "EstimatedDataSize"),
        Some("130")
    );
    assert_eq!(
        text_of(attachment, PAGE_AIRSYNC_BASE, "IsInline"),
        Some("0")
    );
}

#[test]
fn deep_nesting_is_rejected_without_stack_overflow() {
    let depth = MAX_DEPTH + 5;
    let mut raw = vec![0x03, 0x01, 0x6A, 0x00];
    let start = raw.len();
    // AirSync.Sync（token 0x05 | 内容位 0x40 = 0x45），页保持 0；连续嵌套超过上限。
    raw.resize(start + depth, 0x45);
    raw.resize(start + depth * 2, 0x01);
    assert_eq!(decode(&raw), Err(WbxmlError::DepthExceeded));
}

#[test]
fn text_with_nul_is_rejected() {
    let node = WbxmlNode::text(PAGE_EMAIL, "Subject", "bad\0text");
    assert_eq!(encode(&node), Err(WbxmlError::NulInText));

    let nested = WbxmlNode::with_children(PAGE_AIRSYNC, "Sync", vec![node]);
    assert_eq!(encode(&nested), Err(WbxmlError::NulInText));

    let mut writer = WbxmlWriter::new();
    assert_eq!(writer.write_node(&nested), Err(WbxmlError::NulInText));
    assert_eq!(writer.finish(), WBXML_HEADER.to_vec());
}

#[test]
fn global_tokens_are_rejected_as_unsupported() {
    // 0x40..=0x44 是全局 token（EXT_I_0/1/2、PI、LITERAL_C），不是元素 token。
    for b in 0x40u8..=0x44 {
        assert_eq!(
            decode(&[0x03, 0x01, 0x6A, 0x00, b]),
            Err(WbxmlError::UnsupportedToken(b)),
            "top-level global token 0x{b:02x}"
        );
        // 元素内容中的全局 token 同样报 UnsupportedToken。
        assert_eq!(
            decode(&[0x03, 0x01, 0x6A, 0x00, 0x00, 0x07, 0x56, b, 0x01]),
            Err(WbxmlError::UnsupportedToken(b)),
            "in-element global token 0x{b:02x}"
        );
    }
    // 边界：0x3F 裸 token 与 0x45（带内容位）仍按元素 token 处理。
    let raw = [0x03, 0x01, 0x6A, 0x00, 0x00, 0x07, 0x3F];
    assert!(decode(&raw).is_ok());
    let raw = [0x03, 0x01, 0x6A, 0x00, 0x45, 0x01];
    assert!(decode(&raw).is_ok());
}

#[test]
fn skips_non_empty_string_table() {
    // header(4) + strtbl len=2 + "ab" + SWITCH_PAGE(0,7) FolderSync/SyncKey "1"
    let raw = [
        0x03, 0x01, 0x6A, 0x02, b'a', b'b', 0x00, 0x07, 0x56, 0x52, 0x03, b'1', 0x00, 0x01, 0x01,
    ];
    let nodes = decode(&raw).expect("decode with non-empty string table");
    assert_eq!(nodes.len(), 1);
    let root = &nodes[0];
    assert_eq!(root.page, PAGE_FOLDER_HIERARCHY);
    assert_eq!(root.name, Some("FolderSync"));
    assert_eq!(text_of(root, PAGE_FOLDER_HIERARCHY, "SyncKey"), Some("1"));
}

#[test]
fn max_depth_boundary_is_accepted() {
    // N 个嵌套元素的最深 depth 为 N-1：恰好 MAX_DEPTH 个元素应通过。
    let mut raw = vec![0x03, 0x01, 0x6A, 0x00];
    raw.extend(std::iter::repeat_n(0x45u8, MAX_DEPTH));
    raw.extend(std::iter::repeat_n(0x01u8, MAX_DEPTH));
    let nodes = decode(&raw).expect("exactly MAX_DEPTH elements should decode");
    assert_eq!(nodes.len(), 1);
    let mut depth = 1;
    let mut node = &nodes[0];
    while let Some(child) = node.children.first() {
        depth += 1;
        node = child;
    }
    assert_eq!(depth, MAX_DEPTH);

    // 多一个元素即超出上限。
    let mut raw = vec![0x03, 0x01, 0x6A, 0x00];
    raw.extend(std::iter::repeat_n(0x45u8, MAX_DEPTH + 1));
    raw.extend(std::iter::repeat_n(0x01u8, MAX_DEPTH + 1));
    assert_eq!(decode(&raw), Err(WbxmlError::DepthExceeded));
}

#[test]
fn malformed_str_i_and_opaque_keeps_last_opaque() {
    // 畸形输入：同时出现 STR_I 与 OPAQUE。当前语义是 opaque 覆盖 text（不报错）。
    let raw = [
        0x03, 0x01, 0x6A, 0x00, 0x00, 0x07, 0x56, 0x03, b'a', 0x00, 0xC3, 0x01, 0xAA, 0x01,
    ];
    let nodes = decode(&raw).expect("decode STR_I + OPAQUE");
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].value, WbxmlValue::Opaque(vec![0xAA]));
}

fn raw_single_element(content: &[u8]) -> Vec<u8> {
    let mut raw = WBXML_HEADER.to_vec();
    // AirSync.Sync（token 0x05 | 内容位 0x40 = 0x45），页保持 0。
    raw.push(0x45);
    raw.extend_from_slice(content);
    raw.push(0x01);
    raw
}

fn push_str_i(raw: &mut Vec<u8>, text: &[u8]) {
    raw.push(0x03);
    raw.extend_from_slice(text);
    raw.push(0x00);
}

fn push_opaque(raw: &mut Vec<u8>, data: &[u8]) {
    raw.push(0xC3);
    raw.extend_from_slice(&mb_uint(data.len()));
    raw.extend_from_slice(data);
}

#[test]
fn strict_decode_rejects_invalid_utf8_while_default_is_lossy() {
    let raw = raw_single_element(&[0x03, 0xFF, 0xFE, 0x00]);
    let loose = decode(&raw).expect("default decode remains lossy");
    assert_eq!(loose[0].text_value(), Some("\u{FFFD}\u{FFFD}"));
    assert_eq!(decode_strict(&raw), Err(WbxmlError::InvalidUtf8));
}

#[test]
fn strict_decode_preserves_valid_non_ascii_and_concatenates_str_i() {
    let mut content = Vec::new();
    push_str_i(&mut content, "ab".as_bytes());
    push_str_i(&mut content, "cd 主题 ✓".as_bytes());
    let raw = raw_single_element(&content);
    for nodes in [
        decode(&raw).expect("default decode"),
        decode_strict(&raw).expect("strict decode"),
    ] {
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].text_value(), Some("abcd 主题 ✓"));
    }
}

#[test]
fn strict_decode_rejects_mixed_str_i_and_opaque_in_either_order() {
    let mut text_then_opaque = Vec::new();
    push_str_i(&mut text_then_opaque, b"hello");
    push_opaque(&mut text_then_opaque, &[0xFF]);
    let raw = raw_single_element(&text_then_opaque);
    assert_eq!(decode_strict(&raw), Err(WbxmlError::MixedStrAndOpaque));
    // 默认模式保持 OPAQUE 优先的既有行为。
    let loose = decode(&raw).expect("default decode");
    assert_eq!(loose[0].value, WbxmlValue::Opaque(vec![0xFF]));

    let mut opaque_then_text = Vec::new();
    push_opaque(&mut opaque_then_text, b"raw");
    push_str_i(&mut opaque_then_text, b"text");
    let raw = raw_single_element(&opaque_then_text);
    assert_eq!(decode_strict(&raw), Err(WbxmlError::MixedStrAndOpaque));
    assert!(decode(&raw).is_ok());
}

#[test]
fn strict_decode_rejects_duplicate_opaque_while_default_keeps_last() {
    let mut content = Vec::new();
    push_opaque(&mut content, b"first");
    push_opaque(&mut content, b"second");
    let raw = raw_single_element(&content);
    assert_eq!(decode_strict(&raw), Err(WbxmlError::DuplicateOpaque));
    let loose = decode(&raw).expect("default decode");
    assert_eq!(loose[0].value, WbxmlValue::Opaque(b"second".to_vec()));
}

#[test]
fn strict_decode_rejects_airsyncbase_data_with_child_elements() {
    let data = WbxmlNode::with_children(
        PAGE_AIRSYNC_BASE,
        "Data",
        vec![WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "4")],
    );
    let body = WbxmlNode::with_children(PAGE_AIRSYNC_BASE, "Body", vec![data]);
    let raw = encode(&body).expect("encode body with Data child");
    assert_eq!(decode_strict(&raw), Err(WbxmlError::DataWithChildren));
    // 默认模式不新增严格限制。
    assert!(decode(&raw).is_ok());
}

#[test]
fn strict_decode_accepts_clean_text_or_opaque_data() {
    for content in [
        b"Subject: ok\r\n\r\nbody".as_slice(),
        b"\xFF\xFEbinary".as_slice(),
    ] {
        let data = WbxmlNode {
            value: if content.iter().all(|byte| *byte < 0x80) {
                WbxmlValue::Text(String::from_utf8(content.to_vec()).unwrap())
            } else {
                WbxmlValue::Opaque(content.to_vec())
            },
            ..WbxmlNode::new(PAGE_AIRSYNC_BASE, "Data")
        };
        let body = WbxmlNode::with_children(PAGE_AIRSYNC_BASE, "Body", vec![data]);
        let raw = encode(&body).expect("encode clean Data");
        let nodes = decode_strict(&raw).expect("strict decode clean Data");
        assert_eq!(nodes.len(), 1);
    }
}
