use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};

use crate::display::append_json_string;
use crate::scanner::{
    NodeId, Tree, WorkerArena, FLAG_HARDLINK, FLAG_IS_DIR, FLAG_MOUNT_ROOT, FLAG_PARTIAL,
    FLAG_UNREADABLE,
};
use crate::timeutil::now_unix;

pub const DEFAULT_PROGNAME: &str = "disk-explorer";
const NCDU_MAJOR: i64 = 1;
const NCDU_MINOR: i64 = 2;
const NCDU_BINARY_MAGIC: &[u8] = b"\xbfncduEX1";

#[derive(Clone, Default, Debug)]
pub struct Meta {
    pub progname: String,
    pub progver: String,
    pub timestamp: i64,
    pub host: String,
    pub fs_total: i64,
    pub fs_used: i64,
    pub fs_avail: i64,
}

pub fn write_ncdu<W: Write>(w: W, tree: &Tree, mut meta: Meta) -> io::Result<()> {
    if tree.root.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "export ncdu : arbre vide",
        ));
    }
    if meta.progname.is_empty() {
        meta.progname = DEFAULT_PROGNAME.to_string();
    }
    if meta.timestamp == 0 {
        meta.timestamp = now_unix();
    }

    let mut bw = BufWriter::with_capacity(64 << 10, w);
    let mut line = Vec::with_capacity(512);
    let mut last_dev: u64 = 0;

    line.extend_from_slice(format!("[{},{},{{\"progname\":", NCDU_MAJOR, NCDU_MINOR).as_bytes());
    append_json_string(&mut line, meta.progname.as_bytes());
    if !meta.progver.is_empty() {
        line.extend_from_slice(b",\"progver\":");
        append_json_string(&mut line, meta.progver.as_bytes());
    }
    line.extend_from_slice(format!(",\"timestamp\":{}", meta.timestamp).as_bytes());
    if !meta.host.is_empty() {
        line.extend_from_slice(b",\"de_host\":");
        append_json_string(&mut line, meta.host.as_bytes());
    }
    if meta.fs_total > 0 {
        line.extend_from_slice(
            format!(
                ",\"de_fs_total\":{},\"de_fs_used\":{},\"de_fs_avail\":{}",
                meta.fs_total, meta.fs_used, meta.fs_avail
            )
            .as_bytes(),
        );
    }
    line.extend_from_slice(b"},\n");

    let root = tree.node(tree.root);
    if root.is_dir() {
        line.push(b'[');
    }
    append_info(&mut line, tree, tree.root, true, &mut last_dev);
    bw.write_all(&line)?;
    line.clear();

    if root.is_dir() {
        // Iterative traversal matching Go's ncduWriter.writeChildren
        let mut stack: Vec<NodeId> = vec![root.first_child];
        while let Some(next_child) = stack.last_mut() {
            let cid = *next_child;
            if cid.is_none() {
                bw.write_all(b"]")?;
                stack.pop();
                continue;
            }
            let cnode = tree.node(cid);
            *next_child = cnode.next_sibling;

            line.clear();
            line.extend_from_slice(b",\n");
            if cnode.is_dir() {
                line.push(b'[');
            }
            append_info(&mut line, tree, cid, false, &mut last_dev);
            bw.write_all(&line)?;
            if cnode.is_dir() {
                stack.push(cnode.first_child);
            }
        }
    }

    bw.write_all(b"]\n")?;
    bw.flush()
}

fn append_info(b: &mut Vec<u8>, tree: &Tree, id: NodeId, is_root: bool, last_dev: &mut u64) {
    let n = tree.node(id);
    b.extend_from_slice(b"{\"name\":");
    append_json_string(b, tree.name_bytes(id));
    let own = if n.is_dir() { n.own_size } else { n.size };
    if own > 0 {
        b.extend_from_slice(format!(",\"asize\":{},\"dsize\":{}", own, own).as_bytes());
    }
    if n.is_dir() && !is_root && (n.flags & FLAG_MOUNT_ROOT) != 0 {
        *last_dev += 1;
        b.extend_from_slice(format!(",\"dev\":{}", *last_dev).as_bytes());
    }
    if n.mod_time > 0 {
        b.extend_from_slice(format!(",\"mtime\":{}", n.mod_time).as_bytes());
    }
    if (n.flags & FLAG_UNREADABLE) != 0 {
        b.extend_from_slice(b",\"read_error\":true");
    }
    b.push(b'}');
}

// ── Streaming ncdu JSON reader ──────────────────────────────────────────────

#[derive(Debug)]
pub enum NcduError {
    TruncatedEmpty,
    TruncatedAt(u64),
    UnsupportedVersion(String),
    Format(String),
    Io(io::Error),
}

impl std::fmt::Display for NcduError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NcduError::TruncatedEmpty => {
                write!(f, "import ncdu : export ncdu tronqué : entrée vide")
            }
            NcduError::TruncatedAt(off) => write!(
                f,
                "import ncdu : export ncdu tronqué (fin des données à l'octet {})",
                off
            ),
            NcduError::UnsupportedVersion(m) => {
                write!(
                    f,
                    "import ncdu : version de format ncdu non prise en charge : {}",
                    m
                )
            }
            NcduError::Format(m) => write!(f, "import ncdu : export ncdu invalide : {}", m),
            NcduError::Io(e) => write!(f, "import ncdu : {}", e),
        }
    }
}

struct JsonScanner<R: Read> {
    r: BufReader<R>,
    peeked: Option<u8>,
    pos: u64,
    last_complete_pos: u64,
}

impl<R: Read> JsonScanner<R> {
    fn new(r: BufReader<R>) -> Self {
        Self {
            r,
            peeked: None,
            pos: 0,
            last_complete_pos: 0,
        }
    }

    fn next_byte(&mut self) -> Result<Option<u8>, NcduError> {
        if let Some(b) = self.peeked.take() {
            self.pos += 1;
            return Ok(Some(b));
        }
        let buf = self.r.fill_buf().map_err(NcduError::Io)?;
        if buf.is_empty() {
            return Ok(None);
        }
        let b = buf[0];
        self.r.consume(1);
        self.pos += 1;
        Ok(Some(b))
    }

    fn peek_byte(&mut self) -> Result<Option<u8>, NcduError> {
        if self.peeked.is_some() {
            return Ok(self.peeked);
        }
        let buf = self.r.fill_buf().map_err(NcduError::Io)?;
        if buf.is_empty() {
            return Ok(None);
        }
        let b = buf[0];
        self.r.consume(1);
        self.peeked = Some(b);
        Ok(Some(b))
    }

    #[inline]
    fn mark_complete(&mut self) {
        self.last_complete_pos = self.pos;
    }

    #[inline]
    fn eof_err(&self) -> NcduError {
        NcduError::TruncatedAt(self.last_complete_pos)
    }

    fn skip_ws(&mut self) -> Result<Option<u8>, NcduError> {
        loop {
            match self.peek_byte()? {
                Some(b' ' | b'\t' | b'\r' | b'\n') => {
                    self.next_byte()?;
                }
                other => return Ok(other),
            }
        }
    }

    fn expect_byte(&mut self, expected: u8, what: &str) -> Result<(), NcduError> {
        match self.skip_ws()? {
            Some(b) if b == expected => {
                self.next_byte()?;
                Ok(())
            }
            Some(b) => Err(NcduError::Format(format!(
                "attendu '{}' ({}), reçu '{}'",
                expected as char, what, b as char
            ))),
            None => Err(self.eof_err()),
        }
    }

    fn read_string(&mut self) -> Result<String, NcduError> {
        self.expect_byte(b'"', "chaîne")?;
        let mut out = String::new();
        loop {
            let b = self.next_byte()?.ok_or_else(|| self.eof_err())?;
            if b == b'"' {
                return Ok(out);
            }
            if b < 0x20 {
                return Err(NcduError::Format(
                    "caractère de contrôle dans une chaîne".to_string(),
                ));
            }
            if b == b'\\' {
                let esc = self.next_byte()?.ok_or_else(|| self.eof_err())?;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.read_hex4()?;
                        if (0xd800..=0xdbff).contains(&code) {
                            // Surrogate pair
                            if self.peek_byte()? == Some(b'\\') {
                                self.next_byte()?;
                                if self.next_byte()? == Some(b'u') {
                                    let low = self.read_hex4()?;
                                    if (0xdc00..=0xdfff).contains(&low) {
                                        let cp = 0x10000
                                            + (((code as u32 - 0xd800) << 10)
                                                | (low as u32 - 0xdc00));
                                        out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                                        continue;
                                    }
                                }
                                return Err(NcduError::Format(
                                    "paire de substitution invalide".to_string(),
                                ));
                            }
                            out.push('\u{FFFD}');
                        } else if (0xdc00..=0xdfff).contains(&code) {
                            out.push('\u{FFFD}');
                        } else {
                            out.push(char::from_u32(code as u32).unwrap_or('\u{FFFD}'));
                        }
                    }
                    _ => {
                        return Err(NcduError::Format(
                            "séquence d'échappement invalide".to_string(),
                        ))
                    }
                }
            } else if b < 0x80 {
                out.push(b as char);
            } else {
                // Multi-byte UTF-8
                let mut bytes = vec![b];
                let need = if b & 0xe0 == 0xc0 {
                    2
                } else if b & 0xf0 == 0xe0 {
                    3
                } else if b & 0xf8 == 0xf0 {
                    4
                } else {
                    out.push('\u{FFFD}');
                    continue;
                };
                for _ in 1..need {
                    let nb = self.next_byte()?.ok_or_else(|| self.eof_err())?;
                    bytes.push(nb);
                }
                match std::str::from_utf8(&bytes) {
                    Ok(s) => out.push_str(s),
                    Err(_) => out.push('\u{FFFD}'),
                }
            }
        }
    }

    fn read_hex4(&mut self) -> Result<u16, NcduError> {
        let mut val = 0u16;
        for _ in 0..4 {
            let b = self.next_byte()?.ok_or_else(|| self.eof_err())?;
            let d = match b {
                b'0'..=b'9' => (b - b'0') as u16,
                b'a'..=b'f' => (b - b'a' + 10) as u16,
                b'A'..=b'F' => (b - b'A' + 10) as u16,
                _ => return Err(NcduError::Format("hexadécimal invalide".to_string())),
            };
            val = (val << 4) | d;
        }
        Ok(val)
    }

    fn read_number_str(&mut self) -> Result<String, NcduError> {
        let mut s = String::new();
        let first = self.skip_ws()?.ok_or_else(|| self.eof_err())?;
        if !(first == b'-' || first.is_ascii_digit()) {
            return Err(NcduError::Format(format!(
                "nombre attendu, reçu '{}'",
                first as char
            )));
        }
        while let Some(b) = self.peek_byte()? {
            if b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E') {
                s.push(b as char);
                self.next_byte()?;
            } else {
                break;
            }
        }
        Ok(s)
    }

    fn read_i64(&mut self, what: &str) -> Result<i64, NcduError> {
        let s = self.read_number_str()?;
        parse_json_i64(&s)
            .ok_or_else(|| NcduError::Format(format!("entier invalide pour {} : {}", what, s)))
    }

    fn read_bool(&mut self) -> Result<bool, NcduError> {
        match self.skip_ws()? {
            Some(b't') => {
                self.expect_literal(b"true")?;
                Ok(true)
            }
            Some(b'f') => {
                self.expect_literal(b"false")?;
                Ok(false)
            }
            Some(b) => Err(NcduError::Format(format!(
                "booléen attendu, reçu '{}'",
                b as char
            ))),
            None => Err(self.eof_err()),
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), NcduError> {
        for &eb in lit {
            match self.next_byte()? {
                Some(b) if b == eb => {}
                Some(_) => return Err(NcduError::Format("littéral JSON invalide".to_string())),
                None => return Err(self.eof_err()),
            }
        }
        Ok(())
    }

    fn skip_value(&mut self) -> Result<(), NcduError> {
        self.skip_value_at(0)
    }

    /// Depth-capped: unknown metadata values are attacker-controlled when the
    /// export comes from a file or a remote host; unbounded recursion here
    /// would let a crafted export overflow the stack.
    fn skip_value_at(&mut self, depth: usize) -> Result<(), NcduError> {
        const MAX_SKIP_DEPTH: usize = 100;
        if depth > MAX_SKIP_DEPTH {
            return Err(NcduError::Format("valeur JSON trop imbriquée".to_string()));
        }
        match self.skip_ws()? {
            Some(b'"') => {
                let _ = self.read_string()?;
                Ok(())
            }
            Some(b't') => self.expect_literal(b"true"),
            Some(b'f') => self.expect_literal(b"false"),
            Some(b'n') => self.expect_literal(b"null"),
            Some(b'-' | b'0'..=b'9') => {
                let _ = self.read_number_str()?;
                Ok(())
            }
            Some(b'[') => {
                self.next_byte()?;
                if self.skip_ws()? == Some(b']') {
                    self.next_byte()?;
                    return Ok(());
                }
                loop {
                    self.skip_value_at(depth + 1)?;
                    match self.skip_ws()? {
                        Some(b',') => {
                            self.next_byte()?;
                        }
                        Some(b']') => {
                            self.next_byte()?;
                            return Ok(());
                        }
                        Some(_) => return Err(NcduError::Format("tableau mal formé".to_string())),
                        None => return Err(self.eof_err()),
                    }
                }
            }
            Some(b'{') => {
                self.next_byte()?;
                if self.skip_ws()? == Some(b'}') {
                    self.next_byte()?;
                    return Ok(());
                }
                loop {
                    let _ = self.read_string()?;
                    self.expect_byte(b':', "objet")?;
                    self.skip_value_at(depth + 1)?;
                    match self.skip_ws()? {
                        Some(b',') => {
                            self.next_byte()?;
                        }
                        Some(b'}') => {
                            self.next_byte()?;
                            return Ok(());
                        }
                        Some(_) => return Err(NcduError::Format("objet mal formé".to_string())),
                        None => return Err(self.eof_err()),
                    }
                }
            }
            Some(b) => Err(NcduError::Format(format!(
                "valeur JSON invalide '{}'",
                b as char
            ))),
            None => Err(self.eof_err()),
        }
    }

    /// Reads an arbitrary value and returns whether it is "truthy" (for ncdu "excluded").
    fn read_truthy(&mut self) -> Result<bool, NcduError> {
        match self.skip_ws()? {
            Some(b'n') => {
                self.expect_literal(b"null")?;
                Ok(false)
            }
            Some(b'f') => {
                self.expect_literal(b"false")?;
                Ok(false)
            }
            Some(b't') => {
                self.expect_literal(b"true")?;
                Ok(true)
            }
            Some(b'"') => {
                let s = self.read_string()?;
                Ok(!s.is_empty())
            }
            Some(b'-' | b'0'..=b'9') => {
                let s = self.read_number_str()?;
                Ok(s != "0" && s != "0.0")
            }
            _ => {
                self.skip_value()?;
                Ok(true)
            }
        }
    }
}

fn parse_json_i64(s: &str) -> Option<i64> {
    if let Ok(v) = s.parse::<i64>() {
        return Some(v);
    }
    if let Ok(f) = s.parse::<f64>() {
        if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
            return Some(f as i64);
        }
    }
    None
}

fn parse_json_u64(s: &str) -> Option<u64> {
    if let Ok(v) = s.parse::<u64>() {
        return Some(v);
    }
    if let Ok(f) = s.parse::<f64>() {
        if f.is_finite() && f.fract() == 0.0 && f >= 0.0 && f <= u64::MAX as f64 {
            return Some(f as u64);
        }
    }
    None
}

struct RawInfo {
    name: String,
    dsize: i64,
    mtime: i64,
    dev: Option<u64>,
    ino: u64,
    nlink: u64,
    hlnkc: bool,
    read_error: bool,
    excluded: bool,
}

impl RawInfo {
    fn check(&self, is_root: bool) -> Result<(), NcduError> {
        if self.name.is_empty() {
            return Err(NcduError::Format("entrée sans nom".to_string()));
        }
        if self.dsize < 0 {
            return Err(NcduError::Format(format!(
                "taille négative pour {:?}",
                self.name
            )));
        }
        if self.name.as_bytes().contains(&0) {
            return Err(NcduError::Format(format!("nom invalide {:?}", self.name)));
        }
        if !is_root && (self.name == "." || self.name == ".." || self.name.contains('/')) {
            return Err(NcduError::Format(format!(
                "nom d'entrée invalide {:?}",
                self.name
            )));
        }
        Ok(())
    }
}

fn read_info_obj<R: Read>(sc: &mut JsonScanner<R>) -> Result<RawInfo, NcduError> {
    sc.expect_byte(b'{', "objet d'entrée")?;
    let mut info = RawInfo {
        name: String::new(),
        dsize: 0,
        mtime: 0,
        dev: None,
        ino: 0,
        nlink: 0,
        hlnkc: false,
        read_error: false,
        excluded: false,
    };
    if sc.skip_ws()? == Some(b'}') {
        sc.next_byte()?;
        return Ok(info);
    }
    loop {
        let key = sc.read_string()?;
        sc.expect_byte(b':', "objet d'entrée")?;
        match key.as_str() {
            "name" => info.name = sc.read_string()?,
            "dsize" => info.dsize = sc.read_i64("dsize")?,
            "mtime" => info.mtime = sc.read_i64("mtime")?,
            "dev" => {
                let s = sc.read_number_str()?;
                info.dev = parse_json_u64(&s);
            }
            "ino" => {
                let s = sc.read_number_str()?;
                info.ino = parse_json_u64(&s).unwrap_or(0);
            }
            "nlink" => {
                let s = sc.read_number_str()?;
                info.nlink = parse_json_u64(&s).unwrap_or(0);
            }
            "hlnkc" => info.hlnkc = sc.read_bool()?,
            "read_error" => info.read_error = sc.read_bool()?,
            "excluded" => info.excluded = sc.read_truthy()?,
            _ => sc.skip_value()?,
        }
        match sc.skip_ws()? {
            Some(b',') => {
                sc.next_byte()?;
            }
            Some(b'}') => {
                sc.next_byte()?;
                return Ok(info);
            }
            Some(_) => return Err(NcduError::Format("objet d'entrée mal formé".to_string())),
            None => return Err(sc.eof_err()),
        }
    }
}

fn read_meta_obj<R: Read>(sc: &mut JsonScanner<R>) -> Result<Meta, NcduError> {
    sc.expect_byte(b'{', "objet de métadonnées")?;
    let mut meta = Meta::default();
    if sc.skip_ws()? == Some(b'}') {
        sc.next_byte()?;
        return Ok(meta);
    }
    loop {
        let key = sc.read_string()?;
        sc.expect_byte(b':', "métadonnées")?;
        match key.as_str() {
            "progname" => {
                if sc.skip_ws()? == Some(b'"') {
                    meta.progname = sc.read_string()?;
                } else {
                    sc.skip_value()?;
                }
            }
            "progver" => {
                if sc.skip_ws()? == Some(b'"') {
                    meta.progver = sc.read_string()?;
                } else {
                    sc.skip_value()?;
                }
            }
            "de_host" => {
                if sc.skip_ws()? == Some(b'"') {
                    meta.host = sc.read_string()?;
                } else {
                    sc.skip_value()?;
                }
            }
            "timestamp" => {
                if matches!(sc.skip_ws()?, Some(b'-' | b'0'..=b'9')) {
                    let s = sc.read_number_str()?;
                    if let Some(v) = parse_json_i64(&s) {
                        meta.timestamp = v;
                    }
                } else {
                    sc.skip_value()?;
                }
            }
            "de_fs_total" => {
                if matches!(sc.skip_ws()?, Some(b'-' | b'0'..=b'9')) {
                    let s = sc.read_number_str()?;
                    if let Some(v) = parse_json_i64(&s) {
                        meta.fs_total = v;
                    }
                } else {
                    sc.skip_value()?;
                }
            }
            "de_fs_used" => {
                if matches!(sc.skip_ws()?, Some(b'-' | b'0'..=b'9')) {
                    let s = sc.read_number_str()?;
                    if let Some(v) = parse_json_i64(&s) {
                        meta.fs_used = v;
                    }
                } else {
                    sc.skip_value()?;
                }
            }
            "de_fs_avail" => {
                if matches!(sc.skip_ws()?, Some(b'-' | b'0'..=b'9')) {
                    let s = sc.read_number_str()?;
                    if let Some(v) = parse_json_i64(&s) {
                        meta.fs_avail = v;
                    }
                } else {
                    sc.skip_value()?;
                }
            }
            _ => sc.skip_value()?,
        }
        match sc.skip_ws()? {
            Some(b',') => {
                sc.next_byte()?;
            }
            Some(b'}') => {
                sc.next_byte()?;
                return Ok(meta);
            }
            Some(_) => return Err(NcduError::Format("métadonnées mal formées".to_string())),
            None => return Err(sc.eof_err()),
        }
    }
}

pub fn read_ncdu<R: Read>(r: R) -> Result<(Tree, Meta), NcduError> {
    let mut br = BufReader::with_capacity(64 << 10, r);
    {
        let head = br.fill_buf().map_err(NcduError::Io)?;
        if head.is_empty() {
            return Err(NcduError::TruncatedEmpty);
        }
        if head.starts_with(NCDU_BINARY_MAGIC) {
            return Err(NcduError::Format(
                "format binaire de ncdu 2, exporter en JSON (ncdu -o)".to_string(),
            ));
        }
        if head.starts_with(b"\xef\xbb\xbf") {
            br.consume(3);
        }
    }

    let mut sc = JsonScanner::new(br);
    match sc.skip_ws()? {
        None => return Err(NcduError::TruncatedEmpty),
        Some(b'[') => {
            sc.next_byte()?;
            sc.mark_complete();
        }
        Some(_) => {
            return Err(NcduError::Format(
                "un export ncdu est un tableau JSON".to_string(),
            ))
        }
    }

    let major = sc.read_i64("version majeure")?;
    sc.mark_complete();
    if major != NCDU_MAJOR {
        return Err(NcduError::UnsupportedVersion(format!(
            "version majeure {} (seule la version {} est lue)",
            major, NCDU_MAJOR
        )));
    }
    sc.expect_byte(b',', "version mineure")?;
    let _minor = sc.read_i64("version mineure")?;
    sc.mark_complete();
    sc.expect_byte(b',', "objet de métadonnées")?;
    let meta = read_meta_obj(&mut sc)?;
    sc.mark_complete();
    sc.expect_byte(b',', "répertoire racine")?;

    let mut arena = WorkerArena::new();
    let mut seen: HashSet<(u64, u64)> = HashSet::new();

    // Read root entry
    let root_is_dir = match sc.skip_ws()? {
        Some(b'[') => {
            sc.next_byte()?;
            true
        }
        Some(b'{') => false,
        Some(_) => return Err(NcduError::Format("répertoire racine attendu".to_string())),
        None => return Err(sc.eof_err()),
    };
    let root_info = read_info_obj(&mut sc)?;
    sc.mark_complete();
    root_info.check(true)?;
    let root_id = arena.alloc_node(
        0,
        root_info.name.as_bytes(),
        NodeId::NONE,
        root_is_dir,
        root_info.mtime,
    );
    if root_info.read_error {
        arena.nodes[root_id.idx()].flags |= FLAG_UNREADABLE;
    }

    if !root_is_dir {
        arena.nodes[root_id.idx()].size = root_info.dsize;
        arena.nodes[root_id.idx()].file_count = 1;
    } else {
        arena.nodes[root_id.idx()].own_size = root_info.dsize;
        struct DirFrame {
            node: NodeId,
            dev: u64,
            first_child: NodeId,
            last_child: NodeId,
        }
        let mut stack = vec![DirFrame {
            node: root_id,
            dev: root_info.dev.unwrap_or(0),
            first_child: NodeId::NONE,
            last_child: NodeId::NONE,
        }];

        while let Some(top) = stack.last_mut() {
            match sc.skip_ws()? {
                Some(b']') => {
                    sc.next_byte()?;
                    sc.mark_complete();
                    let frame = stack.pop().unwrap();
                    arena.nodes[frame.node.idx()].first_child = frame.first_child;
                    aggregate_dir_in_arena(&mut arena, frame.node);
                }
                Some(b',') => {
                    sc.next_byte()?;
                    let is_dir = match sc.skip_ws()? {
                        Some(b'[') => {
                            sc.next_byte()?;
                            true
                        }
                        Some(b'{') => false,
                        Some(_) => return Err(NcduError::Format("entrée attendue".to_string())),
                        None => return Err(sc.eof_err()),
                    };
                    let info = read_info_obj(&mut sc)?;
                    sc.mark_complete();
                    info.check(false)?;
                    if info.excluded {
                        if is_dir {
                            // Skip remaining elements of this excluded dir array
                            loop {
                                match sc.skip_ws()? {
                                    Some(b']') => {
                                        sc.next_byte()?;
                                        break;
                                    }
                                    Some(b',') => {
                                        sc.next_byte()?;
                                        sc.skip_value()?;
                                    }
                                    Some(_) => {
                                        return Err(NcduError::Format(
                                            "dossier exclu mal formé".to_string(),
                                        ))
                                    }
                                    None => return Err(sc.eof_err()),
                                }
                            }
                        }
                        continue;
                    }

                    let parent_id = top.node;
                    let parent_dev = top.dev;
                    let dev = info.dev.unwrap_or(parent_dev);
                    let cid =
                        arena.alloc_node(0, info.name.as_bytes(), parent_id, is_dir, info.mtime);
                    if info.read_error {
                        arena.nodes[cid.idx()].flags |= FLAG_UNREADABLE;
                    }
                    if top.first_child.is_none() {
                        top.first_child = cid;
                    } else {
                        arena.nodes[top.last_child.idx()].next_sibling = cid;
                    }
                    top.last_child = cid;

                    if is_dir {
                        arena.nodes[cid.idx()].own_size = info.dsize;
                        if dev != parent_dev {
                            arena.nodes[cid.idx()].flags |= FLAG_MOUNT_ROOT;
                        }
                        stack.push(DirFrame {
                            node: cid,
                            dev,
                            first_child: NodeId::NONE,
                            last_child: NodeId::NONE,
                        });
                    } else {
                        let mut sz = info.dsize;
                        arena.nodes[cid.idx()].file_count = 1;
                        if info.hlnkc || info.nlink > 1 {
                            arena.nodes[cid.idx()].flags |= FLAG_HARDLINK;
                            if info.ino != 0 && !seen.insert((dev, info.ino)) {
                                sz = 0;
                            }
                        }
                        arena.nodes[cid.idx()].size = sz;
                    }
                }
                Some(_) => {
                    return Err(NcduError::Format(
                        "séparateur attendu dans un dossier".to_string(),
                    ))
                }
                None => return Err(sc.eof_err()),
            }
        }
    }

    loop {
        match sc.skip_ws()? {
            Some(b',') => {
                sc.next_byte()?;
                sc.skip_value()?;
            }
            Some(b']') => {
                sc.next_byte()?;
                break;
            }
            Some(_) => return Err(NcduError::Format("fin de tableau attendue".to_string())),
            None => return Err(sc.eof_err()),
        }
    }

    if sc.skip_ws()?.is_some() {
        return Err(NcduError::Format(
            "données après la fin de l'export".to_string(),
        ));
    }

    Ok((
        Tree {
            arenas: vec![arena],
            root: root_id,
        },
        meta,
    ))
}

fn aggregate_dir_in_arena(arena: &mut WorkerArena, id: NodeId) {
    let mut size = 0i64;
    let mut files = 0i64;
    let mut dirs = 0i64;
    let mut partial = false;
    let mut cur = arena.nodes[id.idx()].first_child;
    while !cur.is_none() {
        let c = arena.nodes[cur.idx()];
        // Saturating: a crafted export can carry dsize values near
        // i64::MAX; wrapping would silently corrupt the aggregated totals.
        size = size.saturating_add(c.size);
        if (c.flags & FLAG_IS_DIR) != 0 {
            files += c.file_count as i64;
            dirs += 1 + c.dir_count as i64;
        } else {
            files += 1;
        }
        if (c.flags & (FLAG_UNREADABLE | FLAG_PARTIAL)) != 0 {
            partial = true;
        }
        cur = c.next_sibling;
    }
    let n = &mut arena.nodes[id.idx()];
    n.size = n.own_size.saturating_add(size);
    n.file_count = files as i32;
    n.dir_count = dirs as i32;
    if partial {
        n.flags |= FLAG_PARTIAL;
    }
}
