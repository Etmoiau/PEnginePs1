use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use chd::Chd;

const CACHE_SECTORS: usize = 32; // Buffer ultraleve de ~75 KB (zero desperdício de RAM)

enum DiscBackend {
    Raw {
        file: File,
        sector_size: usize,
        header_size: usize,
        cache_base_lba: u32,
        cache_num_sectors: usize,
        cache_buffer: Vec<u8>,
    },
    Chd {
        chd: Chd<BufReader<File>>,
        unit_bytes: usize,
        frames_per_hunk: usize,
        hunk_count: u32,
        cached_hunk: u32,
        hunk_buf: Vec<u8>,
        cmp_buf: Vec<u8>,
    },
}

pub struct Disc {
    backend: DiscBackend,
    pub sector_size: usize,
    pub header_size: usize,
}

impl Disc {
    /// Abre uma imagem .cue, .bin, .iso ou .chd.
    pub fn open(path_str: &str) -> Result<Self, String> {
        let path = Path::new(path_str);
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        if ext == "chd" {
            return Self::open_chd(path);
        }

        let is_cue = ext == "cue";
        let actual_path = if is_cue {
            let content = std::fs::read_to_string(path)
                .map_err(|e| format!("Erro ao ler .cue: {e}"))?;
            let bin_name = content
                .lines()
                .filter_map(|line| {
                    let trimmed = line.trim();
                    if !trimmed.to_ascii_uppercase().starts_with("FILE") {
                        return None;
                    }
                    let first_quote = trimmed.find('"')?;
                    let rest = &trimmed[first_quote + 1..];
                    let end_quote = rest.find('"')?;
                    Some(rest[..end_quote].to_string())
                })
                .next()
                .ok_or_else(|| "Não foi possível encontrar a linha FILE no .cue".to_string())?;
            path.parent().unwrap_or(Path::new("")).join(bin_name)
        } else {
            path.to_path_buf()
        };

        let mut file = File::open(&actual_path)
            .map_err(|e| format!("Erro ao abrir '{}': {e}", actual_path.display()))?;
        let mut sync_bytes = [0u8; 12];
        let is_raw = file.read_exact(&mut sync_bytes).is_ok()
            && sync_bytes[0] == 0
            && sync_bytes[11] == 0
            && sync_bytes[1..11].iter().all(|&b| b == 0xFF);
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;

        let (sector_size, header_size) = if is_raw { (2352, 24) } else { (2048, 0) };
        println!("Imagem de CD aberta: {}", actual_path.display());
        println!("Formato detectado : {} bytes/setor (payload: 2048 bytes)", sector_size);

        let cache_buffer = vec![0u8; sector_size * CACHE_SECTORS];
        Ok(Self {
            backend: DiscBackend::Raw {
                file,
                sector_size,
                header_size,
                cache_base_lba: u32::MAX,
                cache_num_sectors: 0,
                cache_buffer,
            },
            sector_size,
            header_size,
        })
    }

    fn open_chd(path: &Path) -> Result<Self, String> {
        let file = File::open(path)
            .map_err(|e| format!("Erro ao abrir CHD '{}': {e}", path.display()))?;
        let chd = Chd::open(BufReader::new(file), None)
            .map_err(|e| format!("Erro ao decodificar CHD '{}': {e:?}", path.display()))?;

        let hunk_size = chd.header().hunk_size() as usize;
        let hunk_count = chd.header().hunk_count();
        let raw_unit_bytes = chd.header().unit_bytes() as usize;
        let unit_bytes = if raw_unit_bytes == 0 { 2448 } else { raw_unit_bytes };
        let frames_per_hunk = hunk_size / unit_bytes;
        if frames_per_hunk == 0 {
            return Err(format!(
                "CHD inválido: hunk_size ({hunk_size}) menor que unit_bytes ({unit_bytes})"
            ));
        }

        let (sector_size, header_size) = if unit_bytes >= 2352 { (2352, 24) } else { (2048, 0) };
        println!("Imagem CHD aberta : {}", path.display());
        println!(
            "Formato CHD       : {} hunks, {} bytes/unit, {} setores/hunk",
            hunk_count, unit_bytes, frames_per_hunk
        );

        let hunk_buf = chd.get_hunksized_buffer();
        Ok(Self {
            backend: DiscBackend::Chd {
                chd,
                unit_bytes,
                frames_per_hunk,
                hunk_count,
                cached_hunk: u32::MAX,
                hunk_buf,
                cmp_buf: Vec::new(),
            },
            sector_size,
            header_size,
        })
    }

    /// Lê os 2048 bytes de dados de um setor LBA diretamente do cache em RAM.
    pub fn read_sector_data(&mut self, lba: u32) -> Result<[u8; 2048], String> {
        match &mut self.backend {
            DiscBackend::Raw {
                file,
                sector_size,
                header_size,
                cache_base_lba,
                cache_num_sectors,
                cache_buffer,
            } => {
                if lba < *cache_base_lba
                    || lba >= cache_base_lba.saturating_add(*cache_num_sectors as u32)
                {
                    fill_raw_cache(file, *sector_size, cache_buffer, cache_base_lba, cache_num_sectors, lba)?;
                }

                let rel_sector = (lba - *cache_base_lba) as usize;
                let start = rel_sector * *sector_size + *header_size;
                let mut buffer = [0u8; 2048];
                buffer.copy_from_slice(&cache_buffer[start..start + 2048]);
                Ok(buffer)
            }
            DiscBackend::Chd {
                chd,
                unit_bytes,
                frames_per_hunk,
                hunk_count,
                cached_hunk,
                hunk_buf,
                cmp_buf,
            } => {
                let offset = read_chd_frame_offset(
                    chd,
                    *unit_bytes,
                    *frames_per_hunk,
                    *hunk_count,
                    cached_hunk,
                    hunk_buf,
                    cmp_buf,
                    lba,
                )?;
                let mut buffer = [0u8; 2048];
                if *unit_bytes >= 2352 {
                    let frame = &hunk_buf[offset..offset + 2352];
                    let is_raw_sync = frame[0] == 0
                        && frame[11] == 0
                        && frame[1..11].iter().all(|&b| b == 0xFF);
                    let payload_off = if is_raw_sync { 24 } else { 0 };
                    buffer.copy_from_slice(&frame[payload_off..payload_off + 2048]);
                } else {
                    buffer.copy_from_slice(&hunk_buf[offset..offset + 2048]);
                }
                Ok(buffer)
            }
        }
    }

    /// Lê um setor bruto para o DMA do CD-ROM diretamente do cache em RAM.
    pub fn read_sector_raw(&mut self, lba: u32, out: &mut [u8; 2352]) -> Result<(), String> {
        match &mut self.backend {
            DiscBackend::Raw {
                file,
                sector_size,
                header_size: _,
                cache_base_lba,
                cache_num_sectors,
                cache_buffer,
            } => {
                if lba < *cache_base_lba
                    || lba >= cache_base_lba.saturating_add(*cache_num_sectors as u32)
                {
                    fill_raw_cache(file, *sector_size, cache_buffer, cache_base_lba, cache_num_sectors, lba)?;
                }

                let rel_sector = (lba - *cache_base_lba) as usize;
                let start = rel_sector * *sector_size;
                let end = start + *sector_size;

                if *sector_size == 2352 {
                    out.copy_from_slice(&cache_buffer[start..end]);
                } else {
                    out.fill(0);
                    out[24..2072].copy_from_slice(&cache_buffer[start..end]);
                }
                Ok(())
            }
            DiscBackend::Chd {
                chd,
                unit_bytes,
                frames_per_hunk,
                hunk_count,
                cached_hunk,
                hunk_buf,
                cmp_buf,
            } => {
                let offset = read_chd_frame_offset(
                    chd,
                    *unit_bytes,
                    *frames_per_hunk,
                    *hunk_count,
                    cached_hunk,
                    hunk_buf,
                    cmp_buf,
                    lba,
                )?;
                if *unit_bytes >= 2352 {
                    out.copy_from_slice(&hunk_buf[offset..offset + 2352]);
                } else {
                    out.fill(0);
                    out[24..2072].copy_from_slice(&hunk_buf[offset..offset + 2048]);
                }
                Ok(())
            }
        }
    }

    /// Lê SYSTEM.CNF na ISO9660 e extrai o executável de boot indicado em BOOT.
    pub fn extract_boot_executable(&mut self) -> Result<Vec<u8>, String> {
        let pvd = self.read_sector_data(16)?;
        if &pvd[1..6] != b"CD001" {
            return Err("Identificador ISO9660 'CD001' não encontrado no setor 16!".into());
        }
        let root_lba = u32::from_le_bytes(pvd[158..162].try_into().unwrap());
        let root_size = u32::from_le_bytes(pvd[166..170].try_into().unwrap()) as usize;
        let mut root_data = self.read_file_bytes(root_lba, root_size)?;

        let cnf_entry = find_file_in_dir(&root_data, "SYSTEM.CNF")
            .ok_or_else(|| "Arquivo SYSTEM.CNF não encontrado no disco!".to_string())?;
        let cnf_bytes = self.read_file_bytes(cnf_entry.0, cnf_entry.1)?;
        let cnf_text = String::from_utf8_lossy(&cnf_bytes);
        let boot_name = cnf_text.lines().find_map(|line| {
            let clean = line.replace(' ', "");
            if !clean.to_ascii_uppercase().starts_with("BOOT=") {
                return None;
            }
            let file_part = clean.rsplit('\\').next()?;
            Some(file_part.split(';').next().unwrap_or(file_part).to_string())
        }).ok_or_else(|| "Não foi possível extrair a linha BOOT do SYSTEM.CNF".to_string())?;

        println!("Arquivo de Boot identificado: {}", boot_name);
        let entry = find_file_in_dir(&root_data, &boot_name)
            .ok_or_else(|| format!("Executável '{}' não encontrado no disco!", boot_name))?;
        root_data.clear();
        self.read_file_bytes(entry.0, entry.1)
    }

    fn read_file_bytes(&mut self, lba: u32, size: usize) -> Result<Vec<u8>, String> {
        let sectors = size.checked_add(2047)
            .ok_or_else(|| "Tamanho de arquivo ISO inválido.".to_string())? / 2048;
        let mut result = Vec::with_capacity(sectors.saturating_mul(2048));
        for i in 0..sectors {
            let sector_lba = lba.checked_add(i as u32)
                .ok_or_else(|| "LBA fora do intervalo suportado.".to_string())?;
            result.extend_from_slice(&self.read_sector_data(sector_lba)?);
        }
        result.truncate(size);
        Ok(result)
    }
}

/// Preenche o cache de setores para imagens .bin/.iso/.cue em uma única chamada ao SO.
fn fill_raw_cache(
    file: &mut File,
    sector_size: usize,
    cache_buffer: &mut [u8],
    cache_base_lba: &mut u32,
    cache_num_sectors: &mut usize,
    lba: u32,
) -> Result<(), String> {
    let offset = (lba as u64) * (sector_size as u64);
    file.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;

    let mut total_read = 0;
    let target_len = cache_buffer.len();
    while total_read < target_len {
        match file.read(&mut cache_buffer[total_read..]) {
            Ok(0) => break,
            Ok(n) => total_read += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        }
    }

    let sectors_read = total_read / sector_size;
    if sectors_read == 0 {
        return Err("Fim do arquivo de imagem do CD atingido.".to_string());
    }
    *cache_base_lba = lba;
    *cache_num_sectors = sectors_read;
    Ok(())
}

/// Garante que o hunk contendo `lba` está descomprimido em `hunk_buf` e retorna o offset do frame.
#[allow(clippy::too_many_arguments)]
fn read_chd_frame_offset(
    chd: &mut Chd<BufReader<File>>,
    unit_bytes: usize,
    frames_per_hunk: usize,
    hunk_count: u32,
    cached_hunk: &mut u32,
    hunk_buf: &mut Vec<u8>,
    cmp_buf: &mut Vec<u8>,
    lba: u32,
) -> Result<usize, String> {
    let hunk_num = lba / frames_per_hunk as u32;
    if hunk_num >= hunk_count {
        return Err("Fim do arquivo CHD atingido.".to_string());
    }
    if *cached_hunk != hunk_num {
        let mut hunk = chd
            .hunk(hunk_num)
            .map_err(|e| format!("Erro ao acessar hunk {hunk_num} do CHD: {e:?}"))?;
        hunk.read_hunk_in(cmp_buf, hunk_buf)
            .map_err(|e| format!("Erro ao descomprimir hunk {hunk_num} do CHD: {e:?}"))?;
        *cached_hunk = hunk_num;
    }
    let frame_in_hunk = (lba % frames_per_hunk as u32) as usize;
    Ok(frame_in_hunk * unit_bytes)
}

fn find_file_in_dir(dir_data: &[u8], target_name: &str) -> Option<(u32, usize)> {
    let target = target_name.to_ascii_uppercase();
    let mut offset = 0usize;
    while offset < dir_data.len() {
        let entry_len = *dir_data.get(offset)? as usize;
        if entry_len == 0 {
            offset = ((offset / 2048) + 1) * 2048;
            continue;
        }
        let end = offset.checked_add(entry_len)?;
        if end > dir_data.len() || entry_len < 34 {
            return None;
        }
        let lba = u32::from_le_bytes(dir_data.get(offset + 2..offset + 6)?.try_into().ok()?);
        let size = u32::from_le_bytes(dir_data.get(offset + 10..offset + 14)?.try_into().ok()?) as usize;
        let name_len = *dir_data.get(offset + 32)? as usize;
        let name_end = (offset + 33).checked_add(name_len)?;
        if name_end <= end {
            let name = String::from_utf8_lossy(&dir_data[offset + 33..name_end]).to_ascii_uppercase();
            let base = name.split(';').next().unwrap_or(&name);
            if base == target || base.strip_suffix(".CNF") == Some(target.as_str()) {
                return Some((lba, size));
            }
        }
        offset = end;
    }
    None
}
