//! Read-only OSTA UDF (ECMA-167) optical filesystem reader.
//!
//! Reads UDF 1.02–2.60 volumes over the logical 2048-byte sectors of `image::Disc`,
//! supporting ISO 9660/UDF bridge discs and pure UDF discs without unpacking
//! images or reading unbounded metadata.
use super::image::Disc;
use super::{
    Extent, MAX_DESCRIPTORS, MAX_ENTRIES, MAX_EXTENTS, MAX_METADATA_BYTES, OpticalDriveInfo,
    SECTOR, civil_to_system_time, invalid, range,
};
use crate::vfs::DirEntry;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Mutex;
use std::time::SystemTime;

const MAX_VDS_SECTORS: usize = 256;
const MAX_AED_CHAIN: usize = 64;

/// MS-FSA read-only UDFS volume flags: case-sensitive search, case-preserved
/// names, Unicode on disk, and read-only volume.
const UDFS_FLAGS: u32 = 0x80007;
const UDFS_MAX_COMPONENT: u32 = 255;

#[derive(Clone, Copy)]
struct PhysicalPartition {
    number: u16,
    start_sector: u32,
    length_sectors: u32,
}

#[derive(Clone)]
enum PartitionMap {
    Physical {
        start_sector: u32,
        length_sectors: u32,
    },
    Metadata {
        extents: Vec<Extent>,
        length_bytes: u64,
    },
}

#[derive(Clone, Copy)]
struct LongAd {
    length: u32,
    location: u32,
    part_ref: u16,
}

#[derive(Clone, Copy)]
pub(super) struct UdfDirRef {
    part_ref: u16,
    location: u32,
}

pub(super) struct UdfEntry {
    pub(super) metadata: DirEntry,
    pub(super) dir_ref: Option<UdfDirRef>,
    pub(super) extents: Vec<Extent>,
    pub(super) identity: u64,
}

pub(super) struct UdfMedia {
    disc: Mutex<Disc>,
    image_len: u64,
    partitions: Vec<PartitionMap>,
    root: UdfDirRef,
}

fn le16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn le64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn read_long_ad(bytes: &[u8], offset: usize) -> LongAd {
    LongAd {
        length: le32(bytes, offset),
        location: le32(bytes, offset + 4),
        part_ref: le16(bytes, offset + 8),
    }
}

fn valid_tag_checksum(tag: &[u8]) -> bool {
    if tag.len() < 16 {
        return false;
    }
    let mut sum = 0u8;
    for (index, &byte) in tag[..16].iter().enumerate() {
        if index != 4 {
            sum = sum.wrapping_add(byte);
        }
    }
    sum == tag[4]
}

fn parse_tag(sector: &[u8]) -> Option<(u16, u32)> {
    if !valid_tag_checksum(sector) {
        return None;
    }
    Some((le16(sector, 0), le32(sector, 12)))
}

fn read_sector(disc: &mut Disc, sector: u64) -> io::Result<[u8; SECTOR as usize]> {
    let offset = sector
        .checked_mul(SECTOR)
        .ok_or_else(|| invalid("UDF sector offset overflow"))?;
    range(offset, SECTOR, disc.len())?;
    let mut buf = [0u8; SECTOR as usize];
    disc.seek(SeekFrom::Start(offset))?;
    disc.read_exact(&mut buf)?;
    Ok(buf)
}

/// Decodes OSTA Compressed Unicode (CS0) byte sequences.
fn decode_cs0(bytes: &[u8]) -> io::Result<String> {
    let Some((&compression, rest)) = bytes.split_first() else {
        return Ok(String::new());
    };
    match compression {
        8 => Ok(rest.iter().map(|&b| char::from(b)).collect()),
        16 => {
            if !rest.len().is_multiple_of(2) {
                return Err(invalid("invalid UDF UTF-16 identifier"));
            }
            let units = rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u16::from_be_bytes([b[0], b[1]]));
            char::decode_utf16(units)
                .collect::<Result<String, _>>()
                .map_err(|_| invalid("invalid UDF UTF-16 identifier"))
        }
        254 | 255 => Ok(String::new()),
        _ => Err(invalid("unsupported UDF string compression")),
    }
}

/// Decodes a fixed-width ECMA-167 `dstring`, whose final byte holds the length.
fn decode_dstring(field: &[u8]) -> io::Result<String> {
    let Some(&len) = field.last() else {
        return Ok(String::new());
    };
    let len = len as usize;
    if len == 0 {
        return Ok(String::new());
    }
    if len > field.len() - 1 {
        return Err(invalid("UDF dstring length exceeds field"));
    }
    decode_cs0(&field[..len])
}

fn udf_timestamp(bytes: &[u8]) -> Option<SystemTime> {
    if bytes.len() < 12 {
        return None;
    }
    let type_and_tz = le16(bytes, 0);
    let tz_raw = (type_and_tz & 0x0fff) as i32;
    let tz_minutes = if tz_raw >= 2048 {
        tz_raw - 4096
    } else {
        tz_raw
    };
    let tz_offset_seconds = if (type_and_tz >> 12) == 1 && (-1440..=1440).contains(&tz_minutes) {
        i64::from(tz_minutes) * 60
    } else {
        0
    };
    let year = i64::from(le16(bytes, 2));
    let month = i64::from(bytes[4]);
    let day = i64::from(bytes[5]);
    civil_to_system_time(
        year,
        month,
        day,
        bytes[6],
        bytes[7],
        bytes[8],
        tz_offset_seconds,
    )
}

/// Checks whether the Volume Recognition Sequence starting at sector 16
/// declares an ECMA-167 / OSTA UDF volume (`BEA01` + `NSR02`/`NSR03`).
pub(super) fn has_vrs(disc: &mut Disc) -> io::Result<bool> {
    let max_sectors = disc.len() / SECTOR;
    if max_sectors <= 18 {
        return Ok(false);
    }
    let end = (16 + MAX_DESCRIPTORS).min(max_sectors);
    let mut seen_bea = false;
    let mut seen_nsr = false;
    for sector in 16..end {
        let buf = read_sector(disc, sector)?;
        let id = &buf[1..6];
        if id == b"CD001" {
            continue;
        }
        if buf[0] != 0 || buf[6] != 1 {
            break;
        }
        match id {
            b"BEA01" => seen_bea = true,
            b"NSR02" | b"NSR03" if seen_bea => seen_nsr = true,
            b"TEA01" => break,
            b"BOOT2" => {}
            _ => break,
        }
    }
    Ok(seen_bea && seen_nsr)
}

fn find_avdp(disc: &mut Disc) -> io::Result<[u8; SECTOR as usize]> {
    let total_sectors = disc.len() / SECTOR;
    let mut candidates = Vec::with_capacity(3);
    if total_sectors > 256 {
        candidates.push(256);
    }
    if total_sectors > 257 {
        let near_end = total_sectors - 257;
        if near_end != 256 {
            candidates.push(near_end);
        }
    }
    if total_sectors > 0 {
        let last = total_sectors - 1;
        if !candidates.contains(&last) {
            candidates.push(last);
        }
    }
    for sector in candidates {
        let buf = read_sector(disc, sector)?;
        if let Some((2, location)) = parse_tag(&buf)
            && u64::from(location) == sector
        {
            return Ok(buf);
        }
    }
    Err(invalid("UDF anchor volume descriptor pointer not found"))
}

struct ParsedVds {
    pvd_label: Option<String>,
    lvd_label: Option<String>,
    lvd_sector: [u8; SECTOR as usize],
    fsd_ad: LongAd,
    physical_partitions: Vec<PhysicalPartition>,
    raw_maps: Vec<Vec<u8>>,
}

fn parse_vds(disc: &mut Disc, start_sector: u32, length_bytes: u32) -> io::Result<ParsedVds> {
    if length_bytes == 0 || u64::from(length_bytes) > MAX_METADATA_BYTES {
        return Err(invalid("UDF volume descriptor sequence length is invalid"));
    }
    let mut pvd_label = None;
    let mut pvd_seq = 0u32;
    let mut lvd: Option<([u8; SECTOR as usize], u32)> = None;
    let mut physical_partitions: Vec<PhysicalPartition> = Vec::new();
    let mut remaining_sectors = u64::from(length_bytes).div_ceil(SECTOR) as usize;
    let mut current_sector = u64::from(start_sector);
    let mut visited = 0usize;

    while remaining_sectors > 0 && visited < MAX_VDS_SECTORS {
        let buf = read_sector(disc, current_sector)?;
        visited += 1;
        current_sector += 1;
        remaining_sectors -= 1;

        let Some((tag_id, _)) = parse_tag(&buf) else {
            break;
        };
        match tag_id {
            1 => {
                let seq = le32(&buf, 16);
                if pvd_label.is_none() || seq >= pvd_seq {
                    pvd_seq = seq;
                    pvd_label = Some(decode_dstring(&buf[24..56])?);
                }
            }
            3 => {
                // Volume Descriptor Pointer: continues VDS at another extent.
                let next_len = le32(&buf, 16);
                let next_loc = le32(&buf, 20);
                if next_len == 0 || u64::from(next_len) > MAX_METADATA_BYTES {
                    return Err(invalid("UDF VDS continuation length is invalid"));
                }
                current_sector = u64::from(next_loc);
                remaining_sectors = u64::from(next_len).div_ceil(SECTOR) as usize;
            }
            5 => {
                let number = le16(&buf, 22);
                let start = le32(&buf, 188);
                let length = le32(&buf, 192);
                if let Some(existing) = physical_partitions
                    .iter_mut()
                    .find(|part| part.number == number)
                {
                    existing.start_sector = start;
                    existing.length_sectors = length;
                } else {
                    physical_partitions.push(PhysicalPartition {
                        number,
                        start_sector: start,
                        length_sectors: length,
                    });
                }
            }
            6 => {
                let seq = le32(&buf, 16);
                if lvd.as_ref().is_none_or(|(_, prev)| seq >= *prev) {
                    lvd = Some((buf, seq));
                }
            }
            8 => break,
            _ => {}
        }
    }

    let (lvd_sector, _) = lvd.ok_or_else(|| invalid("UDF logical volume descriptor missing"))?;
    let block_size = le32(&lvd_sector, 212);
    if block_size != SECTOR as u32 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "UDF logical block size must be 2048",
        ));
    }
    let lvd_label = Some(decode_dstring(&lvd_sector[84..212])?);
    let fsd_ad = read_long_ad(&lvd_sector, 248);
    let map_table_len = le32(&lvd_sector, 264) as usize;
    let num_part_maps = le32(&lvd_sector, 268) as usize;
    if 440usize
        .checked_add(map_table_len)
        .is_none_or(|end| end > SECTOR as usize)
    {
        return Err(invalid("UDF partition map table exceeds descriptor"));
    }
    let mut raw_maps = Vec::with_capacity(num_part_maps.min(16));
    let mut offset = 440usize;
    let map_end = 440 + map_table_len;
    for _ in 0..num_part_maps {
        if offset + 2 > map_end {
            return Err(invalid("UDF partition map truncated"));
        }
        let len = lvd_sector[offset + 1] as usize;
        if len < 2 || offset + len > map_end {
            return Err(invalid("UDF partition map entry exceeds table"));
        }
        raw_maps.push(lvd_sector[offset..offset + len].to_vec());
        offset += len;
    }

    Ok(ParsedVds {
        pvd_label,
        lvd_label,
        lvd_sector,
        fsd_ad,
        physical_partitions,
        raw_maps,
    })
}

struct ParsedFe {
    is_dir: bool,
    size: u64,
    created: Option<SystemTime>,
    accessed: Option<SystemTime>,
    modified: Option<SystemTime>,
    extents: Vec<Extent>,
}

impl UdfMedia {
    pub(super) fn open(mut disc: Disc) -> io::Result<(Self, OpticalDriveInfo)> {
        let image_len = disc.len();
        let avdp = find_avdp(&mut disc)?;
        let mvds_len = le32(&avdp, 16);
        let mvds_loc = le32(&avdp, 20);
        let rvds_len = le32(&avdp, 24);
        let rvds_loc = le32(&avdp, 28);
        let vds = parse_vds(&mut disc, mvds_loc, mvds_len)
            .or_else(|_| parse_vds(&mut disc, rvds_loc, rvds_len))?;

        if vds.physical_partitions.is_empty() {
            return Err(invalid("UDF has no partition descriptor"));
        }
        let find_phys = |number: u16| -> io::Result<PhysicalPartition> {
            vds.physical_partitions
                .iter()
                .copied()
                .find(|part| part.number == number)
                .ok_or_else(|| invalid("UDF partition map references unknown partition"))
        };

        // Pass 1: build physical partitions so metadata partitions can resolve against them.
        let mut partitions = Vec::with_capacity(vds.raw_maps.len());
        let mut deferred_metadata: Vec<(usize, PhysicalPartition, u32, u32)> = Vec::new();
        for (index, map) in vds.raw_maps.iter().enumerate() {
            match map[0] {
                1 => {
                    if map.len() < 6 {
                        return Err(invalid("UDF Type 1 partition map truncated"));
                    }
                    let phys = find_phys(le16(map, 4))?;
                    partitions.push(PartitionMap::Physical {
                        start_sector: phys.start_sector,
                        length_sectors: phys.length_sectors,
                    });
                }
                2 => {
                    if map.len() < 64 {
                        return Err(invalid("UDF Type 2 partition map truncated"));
                    }
                    let ident = &map[5..28];
                    if ident.starts_with(b"*UDF Metadata Partition") {
                        let phys = find_phys(le16(map, 38))?;
                        let meta_loc = le32(map, 40);
                        let mirror_loc = le32(map, 44);
                        partitions.push(PartitionMap::Physical {
                            start_sector: phys.start_sector,
                            length_sectors: phys.length_sectors,
                        });
                        deferred_metadata.push((index, phys, meta_loc, mirror_loc));
                    } else {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "unsupported UDF Type 2 partition map",
                        ));
                    }
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "unsupported UDF partition map type",
                    ));
                }
            }
        }
        if partitions.is_empty() {
            let phys = vds.physical_partitions[0];
            partitions.push(PartitionMap::Physical {
                start_sector: phys.start_sector,
                length_sectors: phys.length_sectors,
            });
        }

        // Pass 2: resolve UDF 2.50+ Metadata Partition files.
        for (index, phys, meta_loc, mirror_loc) in deferred_metadata {
            let phys_map = [PartitionMap::Physical {
                start_sector: phys.start_sector,
                length_sectors: phys.length_sectors,
            }];
            let load_meta = |loc: u32, disc: &mut Disc| -> io::Result<PartitionMap> {
                let fe = parse_file_entry(disc, &phys_map, image_len, 0, loc, true)?;
                Ok(PartitionMap::Metadata {
                    extents: fe.extents,
                    length_bytes: fe.size,
                })
            };
            let resolved = load_meta(meta_loc, &mut disc).or_else(|err| {
                if mirror_loc != u32::MAX && mirror_loc != meta_loc {
                    load_meta(mirror_loc, &mut disc)
                } else {
                    Err(err)
                }
            })?;
            partitions[index] = resolved;
        }

        // Read File Set Descriptor (tag 256) to locate the root directory ICB.
        if vds.fsd_ad.length & 0x3fff_ffff == 0 {
            return Err(invalid("UDF file set descriptor extent is empty"));
        }
        let fsd_sector = read_partition_sector(
            &mut disc,
            &partitions,
            image_len,
            vds.fsd_ad.part_ref,
            vds.fsd_ad.location,
        )?;
        let (fsd_tag, _) =
            parse_tag(&fsd_sector).ok_or_else(|| invalid("invalid UDF file set descriptor tag"))?;
        if fsd_tag != 256 {
            return Err(invalid("UDF file set descriptor tag mismatch"));
        }
        let root_ad = read_long_ad(&fsd_sector, 400);
        if root_ad.length & 0x3fff_ffff == 0 {
            return Err(invalid("UDF root directory ICB extent is empty"));
        }
        let root = UdfDirRef {
            part_ref: root_ad.part_ref,
            location: root_ad.location,
        };
        // Validate that the root ICB resolves to a directory before publishing.
        let root_fe = parse_file_entry(
            &mut disc,
            &partitions,
            image_len,
            root.part_ref,
            root.location,
            false,
        )?;
        if !root_fe.is_dir {
            return Err(invalid("UDF root ICB is not a directory"));
        }

        let label = vds
            .lvd_label
            .filter(|s| !s.is_empty())
            .or(vds.pvd_label)
            .unwrap_or_default()
            .trim_end_matches([' ', '\0'])
            .to_owned();
        let mut columns = [0u8; 4];
        for (index, byte) in vds.lvd_sector.iter().enumerate() {
            columns[index % 4] = columns[index % 4].wrapping_add(*byte);
        }
        let serial = u32::from_be_bytes(columns);
        let info = OpticalDriveInfo {
            label,
            serial,
            bytes_per_sector: SECTOR as u32,
            total_bytes: image_len,
            filesystem: "UDF",
            filesystem_flags: UDFS_FLAGS,
            max_component_length: UDFS_MAX_COMPONENT,
        };
        Ok((
            Self {
                disc: Mutex::new(disc),
                image_len,
                partitions,
                root,
            },
            info,
        ))
    }

    pub(super) fn read_bytes_at(&self, offset: u64, output: &mut [u8]) -> io::Result<()> {
        range(offset, output.len() as u64, self.image_len)?;
        let mut disc = self.disc.lock().unwrap();
        disc.seek(SeekFrom::Start(offset))?;
        disc.read_exact(output)
    }

    fn scan(
        &self,
        directory: UdfDirRef,
        filter_name: Option<&str>,
        mut visit: impl FnMut(UdfEntry) -> bool,
    ) -> io::Result<()> {
        let mut disc = self.disc.lock().unwrap();
        let dir_fe = parse_file_entry(
            &mut disc,
            &self.partitions,
            self.image_len,
            directory.part_ref,
            directory.location,
            false,
        )?;
        if !dir_fe.is_dir {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        if dir_fe.size > MAX_METADATA_BYTES {
            return Err(invalid("UDF directory exceeds metadata limit"));
        }
        let data = read_extents(&mut disc, self.image_len, &dir_fe.extents, dir_fe.size)?;
        let mut offset = 0usize;
        let mut count = 0usize;
        while offset < data.len() {
            if offset + 38 > data.len() {
                return Err(invalid("UDF file identifier descriptor truncated"));
            }
            let fid = &data[offset..];
            let (tag_id, _) =
                parse_tag(fid).ok_or_else(|| invalid("invalid UDF file identifier tag"))?;
            if tag_id != 257 {
                return Err(invalid("unexpected tag in UDF directory"));
            }
            let characteristics = fid[18];
            let l_fi = fid[19] as usize;
            let icb = read_long_ad(fid, 20);
            let l_iu = le16(fid, 36) as usize;
            let record_len = (38 + l_iu + l_fi + 3) & !3;
            if offset + record_len > data.len() {
                return Err(invalid("UDF file identifier exceeds directory bounds"));
            }
            count += 1;
            if count > MAX_ENTRIES {
                return Err(invalid("UDF directory entry limit exceeded"));
            }
            let name_start = 38 + l_iu;
            let raw_name = &fid[name_start..name_start + l_fi];
            offset += record_len;

            // Bit 2 = Deleted, Bit 3 = Parent, Bit 4 = Metadata stream.
            if characteristics & 0x1c != 0 {
                continue;
            }
            let name = decode_cs0(raw_name)?;
            if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
                return Err(invalid("invalid UDF path component"));
            }
            if let Some(target) = filter_name
                && !name.eq_ignore_ascii_case(target)
            {
                continue;
            }
            if icb.length & 0x3fff_ffff == 0 {
                return Err(invalid("UDF file entry ICB extent is empty"));
            }
            let child_fe = parse_file_entry(
                &mut disc,
                &self.partitions,
                self.image_len,
                icb.part_ref,
                icb.location,
                false,
            )?;
            let is_dir = child_fe.is_dir || (characteristics & 0x02 != 0);
            let hidden = characteristics & 0x01 != 0;
            let identity = partition_block_offset(
                &self.partitions,
                self.image_len,
                icb.part_ref,
                icb.location,
            )
            .unwrap_or((u64::from(icb.part_ref) << 32) | u64::from(icb.location));
            let metadata = DirEntry {
                name,
                is_dir,
                size: if is_dir { 0 } else { child_fe.size },
                created: child_fe.created,
                accessed: child_fe.accessed,
                modified: child_fe.modified,
                attributes: 1 | if is_dir { 0x10 } else { 0x20 } | if hidden { 2 } else { 0 },
            };
            let entry = UdfEntry {
                metadata,
                dir_ref: is_dir.then_some(UdfDirRef {
                    part_ref: icb.part_ref,
                    location: icb.location,
                }),
                extents: child_fe.extents,
                identity,
            };
            if !visit(entry) {
                break;
            }
        }
        Ok(())
    }

    pub(super) fn find(&self, path: &str) -> io::Result<Option<UdfEntry>> {
        let mut directory = self.root;
        let mut components = path.split('\\').filter(|part| !part.is_empty()).peekable();
        while let Some(component) = components.next() {
            let mut found = None;
            self.scan(directory, Some(component), |entry| {
                found = Some(entry);
                false
            })?;
            let entry = found.ok_or(io::ErrorKind::NotFound)?;
            if components.peek().is_none() {
                return Ok(Some(entry));
            }
            directory = entry.dir_ref.ok_or(io::ErrorKind::NotADirectory)?;
        }
        Ok(None)
    }

    pub(super) fn list(&self, path: &str) -> io::Result<Vec<DirEntry>> {
        let directory = match self.find(path)? {
            Some(entry) => entry.dir_ref.ok_or(io::ErrorKind::NotADirectory)?,
            None => self.root,
        };
        let mut entries = Vec::new();
        self.scan(directory, None, |entry| {
            entries.push(entry.metadata);
            true
        })?;
        entries.sort_by_cached_key(|entry| entry.name.to_lowercase());
        Ok(entries)
    }
}

fn partition_block_offset(
    partitions: &[PartitionMap],
    image_len: u64,
    part_ref: u16,
    block: u32,
) -> io::Result<u64> {
    let map = partitions
        .get(part_ref as usize)
        .ok_or_else(|| invalid("UDF partition reference out of range"))?;
    match map {
        PartitionMap::Physical {
            start_sector,
            length_sectors,
        } => {
            if block >= *length_sectors {
                return Err(invalid("UDF block exceeds partition bounds"));
            }
            let offset = (u64::from(*start_sector) + u64::from(block))
                .checked_mul(SECTOR)
                .ok_or_else(|| invalid("UDF block offset overflow"))?;
            range(offset, SECTOR, image_len)?;
            Ok(offset)
        }
        PartitionMap::Metadata {
            extents,
            length_bytes,
        } => {
            let target = u64::from(block)
                .checked_mul(SECTOR)
                .ok_or_else(|| invalid("UDF metadata block offset overflow"))?;
            if target
                .checked_add(SECTOR)
                .is_none_or(|end| end > *length_bytes)
            {
                return Err(invalid("UDF metadata block exceeds metadata file"));
            }
            let mut logical = 0u64;
            for extent in extents {
                if target < logical + extent.length {
                    let within = target - logical;
                    if extent.length - within < SECTOR {
                        return Err(invalid("UDF metadata sector crosses extent boundary"));
                    }
                    let base = extent
                        .image_offset
                        .ok_or_else(|| invalid("UDF metadata block is unallocated"))?;
                    let offset = base
                        .checked_add(within)
                        .ok_or_else(|| invalid("UDF metadata offset overflow"))?;
                    range(offset, SECTOR, image_len)?;
                    return Ok(offset);
                }
                logical += extent.length;
            }
            Err(invalid("UDF metadata block not mapped"))
        }
    }
}

fn read_partition_sector(
    disc: &mut Disc,
    partitions: &[PartitionMap],
    image_len: u64,
    part_ref: u16,
    block: u32,
) -> io::Result<[u8; SECTOR as usize]> {
    let offset = partition_block_offset(partitions, image_len, part_ref, block)?;
    let mut buf = [0u8; SECTOR as usize];
    disc.seek(SeekFrom::Start(offset))?;
    disc.read_exact(&mut buf)?;
    Ok(buf)
}

fn append_partition_extent(
    partitions: &[PartitionMap],
    image_len: u64,
    part_ref: u16,
    block: u32,
    length: u64,
    out: &mut Vec<Extent>,
) -> io::Result<()> {
    let map = partitions
        .get(part_ref as usize)
        .ok_or_else(|| invalid("UDF partition reference out of range"))?;
    match map {
        PartitionMap::Physical {
            start_sector,
            length_sectors,
        } => {
            let sectors_needed = length.div_ceil(SECTOR);
            if u64::from(block)
                .checked_add(sectors_needed)
                .is_none_or(|end| end > u64::from(*length_sectors))
            {
                return Err(invalid("UDF extent exceeds partition bounds"));
            }
            let offset = (u64::from(*start_sector) + u64::from(block))
                .checked_mul(SECTOR)
                .ok_or_else(|| invalid("UDF extent offset overflow"))?;
            range(offset, length, image_len)?;
            if out.len() >= MAX_EXTENTS {
                return Err(invalid("UDF extent chain limit exceeded"));
            }
            out.push(Extent {
                image_offset: Some(offset),
                length,
            });
            Ok(())
        }
        PartitionMap::Metadata {
            extents,
            length_bytes,
        } => {
            let mut target = u64::from(block)
                .checked_mul(SECTOR)
                .ok_or_else(|| invalid("UDF metadata extent offset overflow"))?;
            if target
                .checked_add(length)
                .is_none_or(|end| end > *length_bytes)
            {
                return Err(invalid("UDF metadata extent exceeds metadata file"));
            }
            let mut remaining = length;
            let mut logical = 0u64;
            for extent in extents {
                if remaining == 0 {
                    break;
                }
                if target >= logical + extent.length {
                    logical += extent.length;
                    continue;
                }
                let within = target - logical;
                let take = (extent.length - within).min(remaining);
                let image_offset = extent
                    .image_offset
                    .map(|base| {
                        base.checked_add(within)
                            .ok_or_else(|| invalid("UDF metadata extent overflow"))
                    })
                    .transpose()?;
                if let Some(off) = image_offset {
                    range(off, take, image_len)?;
                }
                if out.len() >= MAX_EXTENTS {
                    return Err(invalid("UDF extent chain limit exceeded"));
                }
                out.push(Extent {
                    image_offset,
                    length: take,
                });
                target += take;
                remaining -= take;
                logical += extent.length;
            }
            if remaining != 0 {
                return Err(invalid("UDF metadata extent truncated"));
            }
            Ok(())
        }
    }
}

fn parse_file_entry(
    disc: &mut Disc,
    partitions: &[PartitionMap],
    image_len: u64,
    part_ref: u16,
    block: u32,
    allow_metadata: bool,
) -> io::Result<ParsedFe> {
    let fe_offset = partition_block_offset(partitions, image_len, part_ref, block)?;
    let mut sector = [0u8; SECTOR as usize];
    disc.seek(SeekFrom::Start(fe_offset))?;
    disc.read_exact(&mut sector)?;
    let (tag_id, _) = parse_tag(&sector).ok_or_else(|| invalid("invalid UDF file entry tag"))?;
    let (l_ea, l_ad, base_offset, created, accessed, modified) = match tag_id {
        261 => {
            let accessed = udf_timestamp(&sector[72..84]);
            let modified = udf_timestamp(&sector[84..96]);
            let l_ea = le32(&sector, 168) as usize;
            let l_ad = le32(&sector, 172) as usize;
            (l_ea, l_ad, 176usize, modified, accessed, modified)
        }
        266 => {
            let accessed = udf_timestamp(&sector[72..84]);
            let modified = udf_timestamp(&sector[84..96]);
            let created = udf_timestamp(&sector[96..108]);
            let l_ea = le32(&sector, 208) as usize;
            let l_ad = le32(&sector, 212) as usize;
            (l_ea, l_ad, 216usize, created, accessed, modified)
        }
        _ => return Err(invalid("unexpected UDF file entry tag")),
    };

    let file_type = sector[16 + 11];
    let is_dir = match file_type {
        4 => true,
        5 => false,
        250 | 251 if allow_metadata => false,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported UDF ICB file type",
            ));
        }
    };
    let ad_type = le16(&sector, 16 + 18) & 7;
    let size = le64(&sector, 56);
    let ad_start = base_offset
        .checked_add(l_ea)
        .ok_or_else(|| invalid("UDF extended attribute length overflow"))?;
    let ad_end = ad_start
        .checked_add(l_ad)
        .ok_or_else(|| invalid("UDF allocation descriptors exceed sector"))?;
    if ad_end > SECTOR as usize {
        return Err(invalid("UDF allocation descriptors exceed sector"));
    }

    let mut extents = Vec::new();
    if ad_type == 3 {
        if size > l_ad as u64 {
            return Err(invalid("UDF inline file size exceeds allocation area"));
        }
        if size > 0 {
            let inline_offset = fe_offset
                .checked_add(ad_start as u64)
                .ok_or_else(|| invalid("UDF inline offset overflow"))?;
            range(inline_offset, size, image_len)?;
            extents.push(Extent {
                image_offset: Some(inline_offset),
                length: size,
            });
        }
    } else {
        let entry_size = match ad_type {
            0 => 8usize,
            1 => 16usize,
            2 => 20usize,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "unsupported UDF allocation descriptor type",
                ));
            }
        };
        let mut ad_buf = sector[ad_start..ad_end].to_vec();
        let mut cur_part = part_ref;
        let mut aed_hops = 0usize;
        'outer: loop {
            let mut pos = 0usize;
            while pos + entry_size <= ad_buf.len() {
                let (raw_len, loc, next_part) = match ad_type {
                    0 => (le32(&ad_buf, pos), le32(&ad_buf, pos + 4), cur_part),
                    1 => (
                        le32(&ad_buf, pos),
                        le32(&ad_buf, pos + 4),
                        le16(&ad_buf, pos + 8),
                    ),
                    2 => (
                        le32(&ad_buf, pos),
                        le32(&ad_buf, pos + 12),
                        le16(&ad_buf, pos + 16),
                    ),
                    _ => unreachable!(),
                };
                pos += entry_size;
                let ext_type = (raw_len >> 30) & 3;
                let ext_len = u64::from(raw_len & 0x3fff_ffff);
                if ext_len == 0 && ext_type != 3 {
                    continue;
                }
                match ext_type {
                    0 => {
                        append_partition_extent(
                            partitions,
                            image_len,
                            next_part,
                            loc,
                            ext_len,
                            &mut extents,
                        )?;
                    }
                    1 | 2 => {
                        if extents.len() >= MAX_EXTENTS {
                            return Err(invalid("UDF extent chain limit exceeded"));
                        }
                        extents.push(Extent {
                            image_offset: None,
                            length: ext_len,
                        });
                    }
                    3 => {
                        aed_hops += 1;
                        if aed_hops > MAX_AED_CHAIN || ext_len > SECTOR {
                            return Err(invalid("UDF allocation extent chain limit exceeded"));
                        }
                        let aed =
                            read_partition_sector(disc, partitions, image_len, next_part, loc)?;
                        let (aed_tag, _) =
                            parse_tag(&aed).ok_or_else(|| invalid("invalid UDF AED tag"))?;
                        if aed_tag != 258 {
                            return Err(invalid("UDF allocation extent descriptor tag mismatch"));
                        }
                        let next_ad_len = le32(&aed, 20) as usize;
                        if 24usize
                            .checked_add(next_ad_len)
                            .is_none_or(|end| end > SECTOR as usize)
                        {
                            return Err(invalid("UDF AED length exceeds sector"));
                        }
                        ad_buf = aed[24..24 + next_ad_len].to_vec();
                        cur_part = next_part;
                        continue 'outer;
                    }
                    _ => unreachable!(),
                }
            }
            break;
        }
    }

    Ok(ParsedFe {
        is_dir,
        size,
        created,
        accessed,
        modified,
        extents,
    })
}

fn read_extents(
    disc: &mut Disc,
    image_len: u64,
    extents: &[Extent],
    length: u64,
) -> io::Result<Vec<u8>> {
    let mut output = vec![0u8; length as usize];
    let mut written = 0usize;
    for extent in extents {
        if written as u64 >= length {
            break;
        }
        let count = extent.length.min(length - written as u64) as usize;
        if let Some(offset) = extent.image_offset {
            range(offset, count as u64, image_len)?;
            disc.seek(SeekFrom::Start(offset))?;
            disc.read_exact(&mut output[written..written + count])?;
        }
        written += count;
    }
    Ok(output)
}
