//! Shared image, PDF, Office/document, encoding, archive, notebook, SQLite, Parquet,
//! and metadata helpers for read tools.

pub mod archive;
pub mod binary_meta;
pub mod document;
pub use aelita_tools_core::util::text_encoding as encoding;
pub mod image;
pub mod link;
pub mod metadata;
pub mod notebook;
pub mod parquet_meta;
pub mod pdf;
pub mod pptx;
pub mod sqlite;

pub use metadata::{
    FileMetadata, bytes_to_metadata, extract_svg_text, should_embed_as_conversation_image,
};
pub use pdf::{PDF_MAX_PAGES_PER_READ, parse_page_range};

pub use image::{
    CompressImageError, compress_image_for_conversation, image_read_output,
    image_read_output_with_metadata,
};
pub use pdf::{
    MAX_PDF_BYTES, PDF_PROCESS_TIMEOUT, extract_pdf_plain_text_cursor, is_pdf_file, make_test_pdf,
    run_document_extraction,
};

// Internal helpers used inside this crate.
pub use pdf::{
    extract_pdf_markdown, extract_pdf_markdown_windowed, handle_pdf_legacy,
    raw_text_to_file_content,
};
