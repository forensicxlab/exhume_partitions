use crate::mbr::{MBRPartitionEntry, MBR};
use prettytable::{Cell, Row, Table};
use std::io::{Read, Seek, SeekFrom};
use std::{collections::HashSet, fmt, io};

/// Hard ceiling for untrusted extended-partition chains.
pub const MAX_EBR_LINKS: usize = 256;

/// Source-relative geometry for bounded EBR inspection. All lengths are explicit
/// so tests and non-Body readers can use the same validated traversal.
#[derive(Clone, Copy, Debug)]
pub struct EbrBounds {
    pub extended_start_lba: u64,
    pub extended_length_sectors: u64,
    pub sector_size: u64,
    pub image_size_bytes: u64,
    pub max_links: usize,
}

#[derive(Debug)]
pub enum EbrError {
    InvalidGeometry(&'static str),
    ArithmeticOverflow(&'static str),
    OutsideContainer { lba: u64, length_sectors: u64 },
    OutsideImage { offset: u64, length: u64 },
    InvalidSignature { lba: u64 },
    InvalidEntry { lba: u64, reason: &'static str },
    Cycle { lba: u64 },
    LinkLimit { maximum: usize },
    Io(io::Error),
}

impl fmt::Display for EbrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidGeometry(reason) => write!(f,"Invalid EBR geometry: {reason}"),
            Self::ArithmeticOverflow(field) => write!(f,"EBR arithmetic overflow: {field}"),
            Self::OutsideContainer {lba,length_sectors} => write!(f,"EBR range at LBA {lba} ({length_sectors} sectors) is outside the extended partition"),
            Self::OutsideImage {offset,length} => write!(f,"EBR byte range at {offset} ({length} bytes) is outside the logical image"),
            Self::InvalidSignature {lba} => write!(f,"Invalid EBR signature at LBA {lba}"),
            Self::InvalidEntry {lba,reason} => write!(f,"Invalid EBR entry at LBA {lba}: {reason}"),
            Self::Cycle {lba} => write!(f,"Cyclic EBR chain at LBA {lba}"),
            Self::LinkLimit {maximum} => write!(f,"EBR chain exceeds the {maximum}-link bound; no complete layout is claimed"),
            Self::Io(error) => write!(f,"Cannot read EBR chain: {error}"),
        }
    }
}
impl std::error::Error for EbrError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}
impl From<io::Error> for EbrError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Inspect an EBR chain iteratively. Link offsets are relative to the original
/// extended partition; logical-data offsets are relative to their current EBR.
/// No recursion, unchecked LBA arithmetic, or short-read suppression is used.
pub fn parse_ebr_checked<R: Read + Seek>(
    reader: &mut R,
    bounds: EbrBounds,
) -> Result<Vec<MBR>, EbrError> {
    if bounds.sector_size < 512
        || bounds.sector_size > 65_536
        || bounds.extended_length_sectors == 0
        || bounds.max_links == 0
        || bounds.max_links > MAX_EBR_LINKS
    {
        return Err(EbrError::InvalidGeometry(
            "sector size, container length or link limit",
        ));
    }
    let container_end = bounds
        .extended_start_lba
        .checked_add(bounds.extended_length_sectors)
        .ok_or(EbrError::ArithmeticOverflow("container end"))?;
    let container_start = bounds
        .extended_start_lba
        .checked_mul(bounds.sector_size)
        .ok_or(EbrError::ArithmeticOverflow("container start bytes"))?;
    let container_bytes = bounds
        .extended_length_sectors
        .checked_mul(bounds.sector_size)
        .ok_or(EbrError::ArithmeticOverflow("container byte length"))?;
    if container_start
        .checked_add(container_bytes)
        .ok_or(EbrError::ArithmeticOverflow("container byte end"))?
        > bounds.image_size_bytes
    {
        return Err(EbrError::OutsideImage {
            offset: container_start,
            length: container_bytes,
        });
    }
    let mut current = bounds.extended_start_lba;
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    loop {
        if !seen.insert(current) {
            return Err(EbrError::Cycle { lba: current });
        }
        if result.len() >= bounds.max_links {
            return Err(EbrError::LinkLimit {
                maximum: bounds.max_links,
            });
        }
        check_container_range(current, 1, bounds.extended_start_lba, container_end)?;
        let offset = current
            .checked_mul(bounds.sector_size)
            .ok_or(EbrError::ArithmeticOverflow("link byte offset"))?;
        let end = offset
            .checked_add(bounds.sector_size)
            .ok_or(EbrError::ArithmeticOverflow("link byte end"))?;
        if end > bounds.image_size_bytes {
            return Err(EbrError::OutsideImage {
                offset,
                length: bounds.sector_size,
            });
        }
        reader.seek(SeekFrom::Start(offset))?;
        let mut bytes = vec![
            0u8;
            usize::try_from(bounds.sector_size)
                .map_err(|_| EbrError::InvalidGeometry("sector allocation"))?
        ];
        reader.read_exact(&mut bytes)?;
        if bytes[510..512] != [0x55, 0xaa] {
            return Err(EbrError::InvalidSignature { lba: current });
        }
        // MBR's legacy decoder receives a fully bounded complete boot sector.
        let mut ebr = MBR::from_bytes(&bytes);
        for extra in &ebr.partition_table[2..] {
            if extra.partition_type != 0 {
                return Err(EbrError::InvalidEntry {
                    lba: current,
                    reason: "additional EBR table entries are unsupported",
                });
            }
        }
        let logical = &mut ebr.partition_table[0];
        if logical.partition_type != 0 {
            if is_extended(logical.partition_type)
                || logical.partition_type == 0xee
                || logical.start_lba == 0
                || logical.size_sectors == 0
            {
                return Err(EbrError::InvalidEntry {
                    lba: current,
                    reason: "invalid logical data extent",
                });
            }
            let absolute = current
                .checked_add(u64::from(logical.start_lba))
                .ok_or(EbrError::ArithmeticOverflow("logical data LBA"))?;
            check_container_range(
                absolute,
                u64::from(logical.size_sectors),
                bounds.extended_start_lba,
                container_end,
            )?;
            logical.start_lba = u32::try_from(absolute)
                .map_err(|_| EbrError::ArithmeticOverflow("legacy logical LBA representation"))?;
            logical.sector_size = usize::try_from(bounds.sector_size)
                .map_err(|_| EbrError::InvalidGeometry("sector size representation"))?;
            logical.first_byte_addr = usize::try_from(
                absolute
                    .checked_mul(bounds.sector_size)
                    .ok_or(EbrError::ArithmeticOverflow("logical byte offset"))?,
            )
            .map_err(|_| EbrError::ArithmeticOverflow("logical byte representation"))?;
        }
        let link = &ebr.partition_table[1];
        let next = if link.partition_type == 0 {
            None
        } else {
            if !is_extended(link.partition_type) {
                return Err(EbrError::InvalidEntry {
                    lba: current,
                    reason: "next link is not an extended partition",
                });
            }
            let absolute = bounds
                .extended_start_lba
                .checked_add(u64::from(link.start_lba))
                .ok_or(EbrError::ArithmeticOverflow("next-link LBA"))?;
            check_container_range(
                absolute,
                u64::from(link.size_sectors).max(1),
                bounds.extended_start_lba,
                container_end,
            )?;
            Some(absolute)
        };
        result.push(ebr);
        match next {
            Some(next) => current = next,
            None => break,
        }
    }
    Ok(result)
}

fn is_extended(kind: u8) -> bool {
    matches!(kind, 0x05 | 0x0f | 0x85)
}
fn check_container_range(lba: u64, length: u64, start: u64, end: u64) -> Result<(), EbrError> {
    let exclusive = lba
        .checked_add(length)
        .ok_or(EbrError::ArithmeticOverflow("LBA range end"))?;
    if lba < start || length == 0 || exclusive > end {
        return Err(EbrError::OutsideContainer {
            lba,
            length_sectors: length,
        });
    }
    Ok(())
}

pub fn print_info(partitions: &Vec<MBRPartitionEntry>) -> String {
    let mut ebr_table = Table::new();
    let mut partitions_table = Table::new();
    partitions_table.add_row(Row::new(vec![
        Cell::new("Bootable"),
        Cell::new("Start (CHS)"),
        Cell::new("End (CHS)"),
        Cell::new("Start (LBA)"),
        Cell::new("Type"),
        Cell::new("Description"),
        Cell::new("First Byte Addr"),
        Cell::new("Size (sectors)"),
    ]));
    for partition in partitions {
        partitions_table.add_row(Row::new(vec![
            Cell::new(&format!("0x{:02X}", partition.boot_indicator)),
            Cell::new(&format!("{:?}", partition.start_chs_tuple())),
            Cell::new(&format!("{:?}", partition.end_chs_tuple())),
            Cell::new(&format!("0x{:X}", partition.start_lba)),
            Cell::new(&format!("0x{:02X}", partition.partition_type)),
            Cell::new(&format!("{:?}", partition.description)),
            Cell::new(&format!("0x{:X}", partition.first_byte_addr)),
            Cell::new(&format!("0x{:X}", partition.size_sectors)),
        ]));
    }

    ebr_table.add_row(Row::new(vec![
        Cell::new("Extented Boot Record Entries"),
        Cell::new(&partitions_table.to_string()),
    ]));
    ebr_table.to_string()
}

#[cfg(test)]
mod checked_tests {
    use super::*;
    use std::io::Cursor;

    fn sector(
        image: &mut [u8],
        lba: usize,
        sector_size: usize,
        data_start: u32,
        data_size: u32,
        next: Option<(u32, u32)>,
    ) {
        let at = lba * sector_size;
        image[at + 510..at + 512].copy_from_slice(&[0x55, 0xaa]);
        image[at + 446 + 4] = 0x83;
        image[at + 446 + 8..at + 446 + 12].copy_from_slice(&data_start.to_le_bytes());
        image[at + 446 + 12..at + 446 + 16].copy_from_slice(&data_size.to_le_bytes());
        if let Some((next, size)) = next {
            image[at + 462 + 4] = 0x0f;
            image[at + 462 + 8..at + 462 + 12].copy_from_slice(&next.to_le_bytes());
            image[at + 462 + 12..at + 462 + 16].copy_from_slice(&size.to_le_bytes());
        }
    }
    fn bounds(sector_size: u64) -> EbrBounds {
        EbrBounds {
            extended_start_lba: 10,
            extended_length_sectors: 80,
            sector_size,
            image_size_bytes: 100 * sector_size,
            max_links: MAX_EBR_LINKS,
        }
    }

    #[test]
    fn checked_links_are_relative_to_extended_base_with_actual_sector_size() {
        for sector_size in [512usize, 4096] {
            let mut image = vec![0u8; 100 * sector_size];
            sector(&mut image, 10, sector_size, 1, 4, Some((20, 60)));
            sector(&mut image, 30, sector_size, 1, 5, None);
            let tables =
                parse_ebr_checked(&mut Cursor::new(image), bounds(sector_size as u64)).unwrap();
            assert_eq!(tables.len(), 2);
            assert_eq!(tables[0].partition_table[0].start_lba, 11);
            assert_eq!(tables[1].partition_table[0].start_lba, 31);
            assert_eq!(
                tables[1].partition_table[0].first_byte_addr,
                31 * sector_size
            );
            assert_eq!(tables[1].partition_table[0].sector_size, sector_size);
        }
    }

    #[test]
    fn checked_cycles_and_hard_link_limits_stop_before_repeated_reads() {
        let mut image = vec![0u8; 100 * 512];
        sector(&mut image, 10, 512, 1, 4, Some((20, 60)));
        sector(&mut image, 30, 512, 1, 5, Some((20, 60)));
        assert!(matches!(
            parse_ebr_checked(&mut Cursor::new(&image), bounds(512)),
            Err(EbrError::Cycle { lba: 30 })
        ));
        let mut limited = bounds(512);
        limited.max_links = 1;
        assert!(matches!(
            parse_ebr_checked(&mut Cursor::new(&image), limited),
            Err(EbrError::LinkLimit { maximum: 1 })
        ));
        limited.max_links = MAX_EBR_LINKS + 1;
        assert!(matches!(
            parse_ebr_checked(&mut Cursor::new(image), limited),
            Err(EbrError::InvalidGeometry(_))
        ));
    }

    #[test]
    fn checked_short_reads_and_out_of_source_ranges_remain_errors() {
        let image = vec![0u8; 10 * 512 + 128];
        assert!(
            matches!(parse_ebr_checked(&mut Cursor::new(image),bounds(512)),Err(EbrError::Io(error)) if error.kind()==io::ErrorKind::UnexpectedEof)
        );
        let mut image = vec![0u8; 100 * 512];
        sector(&mut image, 10, 512, 1, 4, Some((90, 5)));
        assert!(matches!(
            parse_ebr_checked(&mut Cursor::new(&image), bounds(512)),
            Err(EbrError::OutsideContainer { lba: 100, .. })
        ));
        let mut outside = bounds(512);
        outside.extended_length_sectors = 100;
        assert!(matches!(
            parse_ebr_checked(&mut Cursor::new(image), outside),
            Err(EbrError::OutsideImage { .. })
        ));
    }

    #[test]
    fn checked_corrupt_signatures_and_data_extents_are_not_empty_success() {
        let mut image = vec![0u8; 100 * 512];
        assert!(matches!(
            parse_ebr_checked(&mut Cursor::new(&image), bounds(512)),
            Err(EbrError::InvalidSignature { lba: 10 })
        ));
        sector(&mut image, 10, 512, 1, 90, None);
        assert!(matches!(
            parse_ebr_checked(&mut Cursor::new(image), bounds(512)),
            Err(EbrError::OutsideContainer { .. })
        ));
    }
}
