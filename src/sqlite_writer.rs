use std::{
    fmt::Display,
    io::{Seek, SeekFrom, Write},
};

const SQLITE_DB_HEADER_TEMPLATE: [u8; 100] = [
    b'S', b'Q', b'L', b'i', b't', b'e', b' ', b'f', b'o', b'r', b'm', b'a', b't', b' ', b'3',
    0, // Header string
    255, 255, // page size (will be overwritten)
    2,   // Write format (2=WAL)
    2,   // Read format (2=WAL)
    0,   // Amount of reserved space
    64, 32, 32, // Fixed values
    0, 0, 0, 0, // File change counter
    255, 255, 255, 255, // Database size in pages (will be overwritten)
    0, 0, 0, 0, // First freelist page
    0, 0, 0, 0, // Number of freelist pages
    0, 0, 0, 0, // Schema cookie
    0, 0, 0, 4, // Schema format number
    0, 0, 0, 0, // Suggested cache size
    0, 0, 0, 0, // Auto vacuum settings
    0, 0, 0, 1, // Text encoding (1=UTF-8)
    255, 255, 255, 255, // User version number (will be overwritten)
    0, 0, 0, 0, // Auto vacuum settings
    255, 255, 255, 255, // Application id (will be overwritten)
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // Reserved
    0, 0, 0, 0, // Valid-for version
    0, 0x2e, 0x8d, 0xfa, // SQLite version (3.51.2)
];

fn varint_to_bytes(val: u64) -> Vec<u8> {
    if val == 0 {
        return vec![0];
    }

    let bytes_needed = usize::min(val.ilog2() as usize / 7 + 1, 9);
    let mut out = Vec::with_capacity(bytes_needed);
    let bits = if bytes_needed == 9 {
        64
    } else {
        bytes_needed * 7
    };

    for i in 0..(bytes_needed - 1) {
        let byte = (val >> (bits - i * 7)) as u8;
        out.push(byte | 0x80);
    }

    if bytes_needed == 9 {
        out.push(val as u8);
    } else {
        out.push((val & 0x7f) as u8);
    }

    out
}

pub(crate) enum TableValue {
    Null,
    Int(i64),
    Real(f64),
    Blob(Vec<u8>),
    Text(String),
}

impl TableValue {
    fn as_rowid(&self) -> u64 {
        if let TableValue::Int(v) = self {
            *v as u64
        } else {
            panic!("Non-integer value for rowid")
        }
    }

    fn serial_type(&self) -> u64 {
        match self {
            TableValue::Null => 0,
            TableValue::Int(v) if *v == 0 => 8,
            TableValue::Int(v) if *v == 1 => 9,
            TableValue::Int(v) if *v >= -0x80 && *v <= 0x7f => 1,
            TableValue::Int(v) if *v >= -0x8000 && *v <= 0x7fff => 2,
            TableValue::Int(v) if *v >= -0x80_0000 && *v <= 0x7f_ffff => 3,
            TableValue::Int(v) if *v >= -0x8000_0000 && *v <= 0x7fff_ffff => 4,
            TableValue::Int(v) if *v >= -0x8000_0000_0000 && *v <= 0x7fff_ffff_ffff => 5,
            TableValue::Int(_) => 6,
            TableValue::Real(_) => 7,
            TableValue::Blob(data) => (data.len() * 2 + 12) as u64,
            TableValue::Text(text) => (text.len() * 2 + 13) as u64,
        }
    }

    fn to_bytes(&self) -> Vec<u8> {
        fn int_bytes(val: &TableValue, bytes: usize) -> Vec<u8> {
            let TableValue::Int(v) = val else {
                unreachable!()
            };
            v.to_be_bytes()[8 - bytes..8].to_owned()
        }

        match self.serial_type() {
            0 | 8 | 9 => Vec::new(),
            1 => int_bytes(self, 1),
            2 => int_bytes(self, 2),
            3 => int_bytes(self, 3),
            4 => int_bytes(self, 4),
            5 => int_bytes(self, 6),
            6 => int_bytes(self, 8),
            7 => {
                let TableValue::Real(v) = self else {
                    unreachable!()
                };
                v.to_be_bytes().to_vec()
            }
            10 | 11 => panic!("Reserved serial type"),
            v if v & 1 == 0 => {
                let TableValue::Blob(blob) = self else {
                    unreachable!()
                };
                blob.to_owned()
            }
            _ => {
                let TableValue::Text(text) = self else {
                    unreachable!()
                };
                text.as_bytes().to_owned()
            }
        }
    }
}

pub(crate) struct TableRow(pub Vec<TableValue>);

fn row_to_bytes(row: &TableRow, rowid_idx: Option<usize>) -> Vec<u8> {
    let header_bytes: Vec<u8> = row
        .0
        .iter()
        .enumerate()
        .map(|(i, v)| {
            if Some(i) == rowid_idx {
                vec![0u8]
            } else {
                varint_to_bytes(v.serial_type())
            }
        })
        .flatten()
        .collect();

    let content_bytes: Vec<u8> = row
        .0
        .iter()
        .enumerate()
        .map(|(i, v)| {
            if Some(i) == rowid_idx {
                vec![]
            } else {
                v.to_bytes()
            }
        })
        .flatten()
        .collect();

    let size_varint_size1 = (header_bytes.len().ilog2() + 6) / 7;
    let size_varint_size2 = ((header_bytes.len() + size_varint_size1 as usize).ilog2() + 6) / 7;
    let size_varint = varint_to_bytes((header_bytes.len() + size_varint_size2 as usize) as u64);

    [size_varint, header_bytes, content_bytes].concat()
}

fn write_bytes(dest: &mut [u8], idx: usize, data: &[u8]) {
    dest[idx..(idx + data.len())].copy_from_slice(data);
}

fn write_overflow_pages(payload: &[u8], next_page: usize, page_size: usize) -> Vec<Vec<u8>> {
    let overflow_content_size = page_size - 4;

    let last_page = payload.len() / overflow_content_size;

    (0..=last_page)
        .map(|i| {
            let mut page = vec![0u8; page_size];
            if i != last_page {
                write_bytes(&mut page, 0, &(next_page + i).to_be_bytes());
            }

            let from = i * overflow_content_size;
            let to = usize::min((i + 1) * overflow_content_size, payload.len());
            write_bytes(&mut page, 4, &payload[from..to]);
            page
        })
        .collect()
}

struct Cell {
    left_page: Option<Box<BTreePage>>,
    rowid_varint: Option<Vec<u8>>,
    rowid: Option<u64>,
    payload_size_varint: Option<Vec<u8>>,
    main_payload: Option<Vec<u8>>,
    overflow_payload: Option<Vec<u8>>,
    cell_size: usize,
}

impl Cell {
    fn new_table_leaf(rowid: u64, mut payload: Vec<u8>, page_size: usize) -> Cell {
        let payload_size_varint = varint_to_bytes(payload.len() as u64);
        let rowid_varint = varint_to_bytes(rowid);

        let max_main_payload_len = page_size
            - 8 // Page header
            - 2 // Pointer to cell
            - payload_size_varint.len()
            - rowid_varint.len();

        let overflow_payload = if payload.len() > max_main_payload_len {
            Some(payload.split_off(max_main_payload_len - 4)) // Overflow page idx
        } else {
            None
        };

        let cell_size = payload_size_varint.len()
            + rowid_varint.len()
            + payload.len()
            + (if overflow_payload.is_some() { 4 } else { 0 });

        Cell {
            left_page: None,
            rowid_varint: Some(rowid_varint),
            rowid: Some(rowid),
            payload_size_varint: Some(payload_size_varint),
            main_payload: Some(payload),
            overflow_payload,
            cell_size,
        }
    }

    fn new_table_interior(left_page: Box<BTreePage>) -> Cell {
        let rowid = left_page
            .content
            .last()
            .expect("Empty page as child of interior page")
            .rowid
            .expect("Non-table page as child for table page");
        let rowid_varint = varint_to_bytes(rowid);
        let cell_size = rowid_varint.len() + 4;

        Cell {
            left_page: Some(left_page),
            rowid_varint: Some(rowid_varint),
            rowid: Some(rowid),
            payload_size_varint: None,
            main_payload: None,
            overflow_payload: None,
            cell_size,
        }
    }

    fn new_index_leaf(mut payload: Vec<u8>, page_size: usize) -> Cell {
        let payload_size_varint = varint_to_bytes(payload.len() as u64);

        let max_main_payload_len = page_size
            - 8 // Page header
            - 2 // Pointer to cell
            - payload_size_varint.len();

        let overflow_payload = if payload.len() > max_main_payload_len {
            Some(payload.split_off(max_main_payload_len - 4)) // Overflow page idx
        } else {
            None
        };

        let cell_size = payload_size_varint.len()
            + payload.len()
            + (if overflow_payload.is_some() { 4 } else { 0 });

        Cell {
            left_page: None,
            rowid_varint: None,
            rowid: None,
            payload_size_varint: Some(payload_size_varint),
            main_payload: Some(payload),
            overflow_payload,
            cell_size,
        }
    }

    fn new_index_interior(left_page: Box<BTreePage>, page_size: usize) -> Cell {
        let rightmost_child = left_page.content.last().expect("Empty interior page");

        assert!(
            matches!(
                left_page.type_,
                PageType::IndexLeaf | PageType::IndexInterior
            ),
            "Non-index page as child for index page"
        );

        let payload_size_varint = rightmost_child.payload_size_varint.clone().unwrap();

        let max_main_payload_len = page_size
            - 12 // Page header
            - 2 // Pointer to cell
            - 4 // Left page number
            - payload_size_varint.len();

        let mut payload = rightmost_child.main_payload.as_ref().unwrap().clone();
        payload.append(
            &mut rightmost_child
                .overflow_payload
                .as_ref()
                .unwrap_or(&Vec::new())
                .clone(),
        );

        let overflow_payload = if payload.len() > max_main_payload_len {
            Some(payload.split_off(max_main_payload_len - 4)) // Overflow page idx
        } else {
            None
        };

        let cell_size = payload_size_varint.len()
            + 4
            + payload.len()
            + (if overflow_payload.is_some() { 4 } else { 0 });

        Cell {
            left_page: Some(left_page),
            rowid_varint: None,
            rowid: None,
            payload_size_varint: Some(payload_size_varint),
            main_payload: Some(payload),
            overflow_payload,
            cell_size,
        }
    }

    fn write_bytes(
        &self,
        dest: &mut [u8],
        mut offset: usize,
        mut next_page: usize,
        page_size: usize,
    ) -> (usize, Vec<Vec<u8>>) {
        let mut extra_pages = vec![];

        if let Some(left_page) = &self.left_page {
            write_bytes(dest, offset, &(next_page as u32).to_be_bytes());
            offset += 4;

            let mut child_pages = left_page.write_pages_recursive(next_page, page_size, false);
            next_page += child_pages.len();
            extra_pages.append(&mut child_pages);
        }

        if let Some(payload_size_varint) = &self.payload_size_varint {
            write_bytes(dest, offset, payload_size_varint);
            offset += payload_size_varint.len();
        }

        if let Some(rowid_varint) = &self.rowid_varint {
            write_bytes(dest, offset, rowid_varint);
            offset += rowid_varint.len();
        }

        if let Some(main_payload) = &self.main_payload {
            write_bytes(dest, offset, main_payload);
            offset += main_payload.len();
        }

        if let Some(overflow_payload) = &self.overflow_payload {
            write_bytes(dest, offset, &(next_page as u32).to_be_bytes());
            offset += 4;

            let mut overflow_pages = write_overflow_pages(overflow_payload, next_page, page_size);
            // next_page += overflow_pages.len();
            extra_pages.append(&mut overflow_pages);
        }

        (offset, extra_pages)
    }
}

#[derive(Clone, Copy)]
enum PageType {
    TableLeaf,
    TableInterior,
    IndexLeaf,
    IndexInterior,
}

impl PageType {
    fn is_interior(&self) -> bool {
        match self {
            PageType::TableLeaf | PageType::IndexLeaf => false,
            PageType::TableInterior | PageType::IndexInterior => true,
        }
    }
}

struct BTreePage {
    type_: PageType,
    content: Vec<Cell>,
}

impl BTreePage {
    fn write_interior_page(
        &self,
        mut next_page: usize,
        page_size: usize,
        page_one: bool,
    ) -> Vec<Vec<u8>> {
        let cell_content_area_start = page_size
            - self.content[..self.content.len() - 1]
                .iter()
                .map(|c| c.cell_size)
                .sum::<usize>();

        let content_offset = if page_one {
            SQLITE_DB_HEADER_TEMPLATE.len()
        } else {
            0
        };

        let mut main = vec![0u8; page_size];

        // Write Header
        main[content_offset + 0] = match self.type_ {
            PageType::TableInterior => 0x05,
            PageType::IndexInterior => 0x02,
            _ => unreachable!(),
        };
        write_bytes(&mut main, content_offset + 1, &0u16.to_be_bytes()); // No freeblocks
        write_bytes(
            &mut main,
            content_offset + 3,
            &(self.content.len() as u16 - 1).to_be_bytes(),
        );
        write_bytes(
            &mut main,
            content_offset + 5,
            &(cell_content_area_start as u16).to_be_bytes(),
        );
        main[content_offset + 7] = 0; // No fragmented free bytes

        // Write cells
        let mut extra_pages = vec![];
        let mut next_cell_offset = cell_content_area_start;
        let mut next_cell_pointer_offset = content_offset + 12;

        next_page += 1;

        for cell in &self.content[..self.content.len() - 1] {
            write_bytes(
                &mut main,
                next_cell_pointer_offset,
                &(next_cell_offset as u16).to_be_bytes(),
            );
            next_cell_pointer_offset += 2;

            let (new_offset, mut cell_extra_pages) =
                cell.write_bytes(&mut main, next_cell_offset, next_page, page_size);

            next_cell_offset = new_offset;
            next_page += cell_extra_pages.len();
            extra_pages.append(&mut cell_extra_pages);
        }

        // Write rightmost poiner
        let last_cell = self.content.last().expect("Empty interior page");

        write_bytes(
            &mut main,
            content_offset + 8,
            &(next_page as u32).to_be_bytes(),
        );
        let mut cell_extra_pages = last_cell
            .left_page
            .as_ref()
            .unwrap()
            .write_pages_recursive(next_page, page_size, false);
        extra_pages.append(&mut cell_extra_pages);

        [&[main], extra_pages.as_slice()].concat()
    }

    fn write_leaf_page(
        &self,
        mut next_page: usize,
        page_size: usize,
        page_one: bool,
    ) -> Vec<Vec<u8>> {
        let cell_content_area_start =
            page_size - self.content.iter().map(|c| c.cell_size).sum::<usize>();

        let content_offset = if page_one {
            SQLITE_DB_HEADER_TEMPLATE.len()
        } else {
            0
        };

        let mut main = vec![0u8; page_size];

        // Write Header
        main[content_offset + 0] = match self.type_ {
            PageType::TableLeaf => 0x0d,
            PageType::IndexLeaf => 0x0a,
            _ => unreachable!(),
        };
        write_bytes(&mut main, content_offset + 1, &0u16.to_be_bytes()); // No freeblocks
        write_bytes(
            &mut main,
            content_offset + 3,
            &(self.content.len() as u16).to_be_bytes(),
        );
        write_bytes(
            &mut main,
            content_offset + 5,
            &(cell_content_area_start as u16).to_be_bytes(),
        );
        main[content_offset + 7] = 0; // No fragmented free bytes

        // Write cells
        let mut extra_pages = vec![];
        let mut next_cell_offset = cell_content_area_start;
        let mut next_cell_pointer_offset = content_offset + 8;

        next_page += 1;

        for cell in &self.content {
            write_bytes(
                &mut main,
                next_cell_pointer_offset,
                &(next_cell_offset as u16).to_be_bytes(),
            );
            next_cell_pointer_offset += 2;

            let (new_offset, mut cell_extra_pages) =
                cell.write_bytes(&mut main, next_cell_offset, next_page, page_size);

            next_cell_offset = new_offset;
            next_page += cell_extra_pages.len();
            extra_pages.append(&mut cell_extra_pages);
        }

        [&[main], extra_pages.as_slice()].concat()
    }

    fn write_pages_recursive(
        &self,
        next_page: usize,
        page_size: usize,
        page_one: bool,
    ) -> Vec<Vec<u8>> {
        if self.type_.is_interior() {
            self.write_interior_page(next_page, page_size, page_one)
        } else {
            self.write_leaf_page(next_page, page_size, page_one)
        }
    }
}

fn create_leaf_level(
    cells: Vec<Cell>,
    page_type: PageType,
    effective_page_size: usize,
) -> Vec<BTreePage> {
    let max_page_content_size = effective_page_size - 8;
    let mut pages = vec![];
    let mut current_page_cells = vec![];
    let mut current_page_content_size = 0;

    for cell in cells {
        if current_page_content_size + cell.cell_size + 2 > max_page_content_size {
            pages.push(BTreePage {
                type_: page_type,
                content: current_page_cells,
            });
            current_page_cells = vec![];
            current_page_content_size = 0;
        }

        current_page_content_size += cell.cell_size + 2;
        current_page_cells.push(cell);
    }

    if !current_page_cells.is_empty() {
        pages.push(BTreePage {
            type_: page_type,
            content: current_page_cells,
        });
    }

    pages
}

fn create_interior_level(
    cells: Vec<Cell>,
    page_type: PageType,
    effective_page_size: usize,
) -> Vec<BTreePage> {
    let max_page_content_size = effective_page_size - 12;
    let mut pages = vec![];
    let mut current_page_cells = vec![];
    let mut current_page_content_size = 0;

    for cell in cells {
        current_page_content_size += cell.cell_size + 2;
        current_page_cells.push(cell);

        // Overfill the page by one cell, because the last cell is only
        // used for its page pointer and is not actually written.
        if current_page_content_size >= max_page_content_size {
            pages.push(BTreePage {
                type_: page_type,
                content: current_page_cells,
            });
            current_page_cells = vec![];
            current_page_content_size = 0;
        }
    }

    if !current_page_cells.is_empty() {
        pages.push(BTreePage {
            type_: page_type,
            content: current_page_cells,
        });
    }

    pages
}

fn create_btree_level(
    cells: Vec<Cell>,
    page_type: PageType,
    effective_page_size: usize,
) -> Vec<BTreePage> {
    if page_type.is_interior() {
        create_interior_level(cells, page_type, effective_page_size)
    } else {
        create_leaf_level(cells, page_type, effective_page_size)
    }
}

pub(crate) struct Table {
    name: String,
    sql: String,
    /// Index into tableRow.values, to specify the rowid column.
    rowid_idx: Option<usize>,
    rows: Vec<TableRow>,
}

impl Table {
    pub(crate) fn new(name: &str, sql: &str, integer_primary_key_col: Option<usize>) -> Table {
        Table {
            name: name.to_owned(),
            sql: sql.to_owned(),
            rowid_idx: integer_primary_key_col,
            rows: vec![],
        }
    }

    pub(crate) fn add_row(&mut self, row: TableRow) {
        self.rows.push(row);
    }

    fn to_pages(&self, next_page: usize, page_size: usize, page_one: bool) -> Vec<Vec<u8>> {
        // Subtracting the Header here means that all pages are filled
        // with data as if they contain the DB header. This is not ideal,
        // but simplifies the rest of the code.
        let effective_page_size = if page_one {
            page_size - SQLITE_DB_HEADER_TEMPLATE.len()
        } else {
            page_size
        };

        let leaf_cells = self
            .rows
            .iter()
            .enumerate()
            .map(|(idx, row)| {
                let rowid = self
                    .rowid_idx
                    .map_or(idx as u64, |rowid_idx| row.0[rowid_idx].as_rowid());
                Cell::new_table_leaf(
                    rowid,
                    row_to_bytes(row, self.rowid_idx),
                    effective_page_size,
                )
            })
            .collect();

        let mut pages = create_btree_level(leaf_cells, PageType::TableLeaf, effective_page_size);
        while pages.len() > 1 {
            let int_cells = pages
                .into_iter()
                .map(|page| Cell::new_table_interior(Box::new(page)))
                .collect();
            pages = create_btree_level(int_cells, PageType::TableInterior, effective_page_size);
        }

        // When actually generating the bytes for the pages, only the first page will leave space for the DB header.
        pages[0].write_pages_recursive(next_page, page_size, page_one)
    }
}

enum DBObjectType {
    Table,
    Index,
    View,
    Trigger,
}

impl Display for DBObjectType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DBObjectType::Table => write!(f, "table"),
            DBObjectType::Index => write!(f, "index"),
            DBObjectType::View => write!(f, "view"),
            DBObjectType::Trigger => write!(f, "trigger"),
        }
    }
}

struct TableDefinition {
    type_: DBObjectType,
    name: String,
    tbl_name: String,
    root_page: usize,
    sql: String,
}

pub(crate) trait DBOutput: Write + Seek {}
impl<W: Write + Seek> DBOutput for W {}

pub(crate) struct Database {
    tables: Vec<TableDefinition>,
    page_size: usize,
    app_id: [u8; 4],
    user_version: u32,
    output: Box<dyn DBOutput>,
    next_page: usize,
}

impl Database {
    pub(crate) fn open(
        mut target: Box<dyn DBOutput>,
        page_size: usize,
        app_id: [u8; 4],
        user_version: u32,
    ) -> std::io::Result<Database> {
        // Write blank page one
        target.write_all(&vec![0; page_size])?;

        Ok(Database {
            tables: vec![],
            page_size,
            app_id,
            user_version,
            output: target,
            // Page numbers are 1-based. The first page is reserved for the schema_table, so the first usable page number is 2
            next_page: 2,
        })
    }

    pub(crate) fn write_table(&mut self, table: Table) -> std::io::Result<()> {
        let root_page = self.next_page;
        let pages = table.to_pages(self.next_page, self.page_size, false);
        self.next_page += pages.len();

        for page in pages {
            self.output.write_all(&page)?;
        }

        self.tables.push(TableDefinition {
            type_: DBObjectType::Table,
            name: table.name.clone(),
            tbl_name: table.name.clone(),
            root_page,
            sql: table.sql.clone(),
        });
        Ok(())
    }

    fn create_schema_table(&self) -> Table {
        let rows: Vec<TableRow> = self
            .tables
            .iter()
            .map(|def| {
                TableRow(vec![
                    TableValue::Text(def.type_.to_string()),
                    TableValue::Text(def.name.clone()),
                    TableValue::Text(def.tbl_name.clone()),
                    TableValue::Int(def.root_page as i64),
                    TableValue::Text(def.sql.clone()),
                ])
            })
            .collect();

        Table {
            name: "sqlite_schema".to_owned(),
            sql: "CREATE TABLE sqlite_schema(type text, name text, tbl_name text, rootpage integer, sql text);".to_owned(),
            rowid_idx: None,
            rows,
        }
    }

    fn write_header(&mut self) -> std::io::Result<()> {
        let mut header: Vec<u8> = SQLITE_DB_HEADER_TEMPLATE.into();
        write_bytes(&mut header, 16, &(self.page_size as u16).to_be_bytes());
        write_bytes(&mut header, 28, &(self.next_page as u32 - 1).to_be_bytes());
        write_bytes(&mut header, 60, &self.user_version.to_be_bytes());
        write_bytes(&mut header, 68, &self.app_id);

        self.output.write_all(&header)?;
        Ok(())
    }

    pub(crate) fn finish(mut self) -> std::io::Result<()> {
        let schema_table = self.create_schema_table();
        // Subtract 1 from the next page idx, because the first page of the schema table must be
        // page one. The other pages are simply appended to the already existing pages.
        // This works because a page does not include its own page number.
        let schema_pages = schema_table.to_pages(self.next_page - 1, self.page_size, true);

        for page in schema_pages[1..].iter() {
            self.output.write_all(page)?;
        }
        self.next_page += schema_pages.len() - 1;

        self.output.seek(SeekFrom::Start(0))?;
        self.output.write_all(&schema_pages[0])?;
        self.output.seek(SeekFrom::Start(0))?;
        self.write_header()?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::sqlite_writer::{
        BTreePage, Cell, PageType, Table, TableRow, TableValue, row_to_bytes,
    };

    #[test]
    fn test_row_to_bytes() {
        let row = TableRow(vec![
            TableValue::Null,
            TableValue::Int(0),
            TableValue::Int(1),
            TableValue::Int(0x2),
            TableValue::Int(0x200),
            TableValue::Int(0x2_0000),
            TableValue::Int(0x200_0000),
            TableValue::Int(0x2_0000_0000),
            TableValue::Int(0x2_0000_0000_0000),
            TableValue::Real(0.5),
            TableValue::Blob(vec![0, 1, 2, 3]),
            TableValue::Text("Test".to_owned()),
        ]);
        let bytes = row_to_bytes(&row, None);
        assert_eq!(
            bytes,
            [
                13, // header size
                0, 8, 9, 1, 2, 3, 4, 5, 6, 7, 20, 21, // serial types
                2,  // 0x2
                2, 0, // 0x200
                2, 0, 0, // 0x2_0000
                2, 0, 0, 0, // 0x200_0000
                0, 2, 0, 0, 0, 0, // 0x2_0000_0000
                0, 2, 0, 0, 0, 0, 0, 0, // 0x2_0000_0000_0000
                0x3f, 0xe0, 0, 0, 0, 0, 0, 0, // 0.5
                0, 1, 2, 3, // [0, 1, 2, 3]
                84, 101, 115, 116, // "Test"
            ]
        )
    }

    #[test]
    fn test_write_leaf_page() {
        let page = BTreePage {
            type_: PageType::TableLeaf,
            content: vec![
                Cell::new_table_leaf(0, vec![1, 2, 3], 32),
                Cell::new_table_leaf(1, vec![4, 5, 6], 32),
                Cell::new_table_leaf(2, vec![7, 8, 9], 32),
            ],
        };

        let byte_pages = page.write_pages_recursive(1, 32, false);

        assert_eq!(
            byte_pages,
            [[
                13, 0, 0, 0, 3, 0, 17, 0, // Header
                0, 17, 0, 22, 0, 27, // Cell pointers
                0, 0, 0, // Unallocated region
                3, 0, 1, 2, 3, // Cell 0
                3, 1, 4, 5, 6, // Cell 1
                3, 2, 7, 8, 9 // Cell 2
            ]]
        );
    }

    #[test]
    fn test_write_leaf_page_overflow() {
        let page = BTreePage {
            type_: PageType::TableLeaf,
            content: vec![Cell::new_table_leaf(0, vec![5u8; 32], 32)],
        };

        let byte_pages = page.write_pages_recursive(0, 32, false);

        assert_eq!(
            byte_pages,
            [
                [
                    13, 0, 0, 0, 1, 0, 10, 0, // Header
                    0, 10, // Cell pointer
                    32, 0, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, // Data
                    0, 0, 0, 1 // Overflow page
                ],
                [
                    0, 0, 0, 0, // Overflow terminator
                    // Data
                    5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                    0
                ]
            ]
        );
    }

    #[test]
    fn test_write_btree_levels() {
        let table = Table {
            name: "test".to_owned(),
            sql: "".to_owned(),
            rowid_idx: Some(0),
            rows: vec![
                TableRow(vec![TableValue::Int(0), TableValue::Blob(vec![0u8; 16])]),
                TableRow(vec![TableValue::Int(1), TableValue::Blob(vec![1u8; 16])]),
                TableRow(vec![TableValue::Int(2), TableValue::Blob(vec![2u8; 16])]),
            ],
        };

        let pages = table.to_pages(1, 32, false);
        assert_eq!(
            pages,
            [
                [
                    5, 0, 0, 0, 2, 0, 22, 0, 0, 0, 0, 4, 0, 22, 0, 27, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                    2, 0, 0, 0, 0, 3, 1
                ],
                [
                    13, 0, 0, 0, 1, 0, 11, 0, 0, 11, 0, 19, 0, 3, 0, 44, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                    0, 0, 0, 0, 0, 0, 0
                ],
                [
                    13, 0, 0, 0, 1, 0, 11, 0, 0, 11, 0, 19, 1, 3, 0, 44, 1, 1, 1, 1, 1, 1, 1, 1, 1,
                    1, 1, 1, 1, 1, 1, 1
                ],
                [
                    13, 0, 0, 0, 1, 0, 11, 0, 0, 11, 0, 19, 2, 3, 0, 44, 2, 2, 2, 2, 2, 2, 2, 2, 2,
                    2, 2, 2, 2, 2, 2, 2
                ]
            ]
        );
    }
}
