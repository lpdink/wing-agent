use std::{collections::HashMap, fs::OpenOptions, io::Read, path::Path, sync::OnceLock};

const SITE_LIMIT: u64 = 2 * 1024 * 1024;
const SITE_TABLES: &[&str] = &[
    "/etc/mime.types",
    "/etc/httpd/mime.types",
    "/etc/httpd/conf/mime.types",
    "/etc/apache/mime.types",
    "/etc/apache2/mime.types",
    "/usr/local/etc/httpd/conf/mime.types",
    "/usr/local/lib/netscape/mime.types",
    "/usr/local/etc/mime.types",
];

/// Called on the blocking workspace lane, including the first initialization.
pub(super) fn guess(name: &str) -> Option<&'static str> {
    static TYPES: OnceLock<HashMap<String, String>> = OnceLock::new();
    let path = Path::new(name);
    let suffix = path.extension()?.to_str()?;
    let lower = suffix.to_ascii_lowercase();
    let suffix = match lower.as_str() {
        "svgz" => "svg".into(),
        "tgz" | "taz" | "tz" | "tbz2" | "txz" => "tar".into(),
        _ if matches!(suffix, "gz" | "bz2" | "xz" | "Z" | "br") => Path::new(path.file_stem()?)
            .extension()?
            .to_str()?
            .to_ascii_lowercase(),
        _ => lower,
    };
    TYPES
        .get_or_init(|| {
            let mut types = DEFAULT_MIME_TYPES
                .iter()
                .map(|(ext, mime)| (String::from(*ext), String::from(*mime)))
                .collect();
            for path in SITE_TABLES {
                load_site(path, &mut types);
            }
            types
        })
        .get(&suffix)
        .map(String::as_str)
}

fn load_site(path: &str, types: &mut HashMap<String, String>) {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let Ok(file) = options.open(path) else {
        return;
    };
    if !file
        .metadata()
        .is_ok_and(|info| info.is_file() && info.len() <= SITE_LIMIT)
    {
        return;
    }
    let mut content = String::new();
    if file.take(SITE_LIMIT).read_to_string(&mut content).is_err() {
        return;
    }
    for line in content.lines() {
        let mut fields = line
            .split_whitespace()
            .take_while(|field| !field.starts_with('#'));
        let Some(media) = fields.next().filter(|media| valid_mime(media)) else {
            continue;
        };
        for extension in fields {
            types.insert(extension.to_ascii_lowercase(), media.to_ascii_lowercase());
        }
    }
}

fn valid_mime(mime: &str) -> bool {
    mime.split_once('/').is_some_and(|(kind, subtype)| {
        [kind, subtype].iter().all(|token| {
            !token.is_empty()
                && token.bytes().all(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, b'-' | b'+' | b'.' | b'_' | b'!')
                })
        })
    })
}
/// Values from CPython 3.12 mimetypes._types_map_default.
const DEFAULT_MIME_TYPES: &[(&str, &str)] = &[
    ("3g2", "audio/3gpp2"),
    ("3gp", "audio/3gpp"),
    ("3gpp", "audio/3gpp"),
    ("3gpp2", "audio/3gpp2"),
    ("a", "application/octet-stream"),
    ("aac", "audio/aac"),
    ("adts", "audio/aac"),
    ("ai", "application/postscript"),
    ("aif", "audio/x-aiff"),
    ("aifc", "audio/x-aiff"),
    ("aiff", "audio/x-aiff"),
    ("ass", "audio/aac"),
    ("au", "audio/basic"),
    ("avi", "video/x-msvideo"),
    ("avif", "image/avif"),
    ("bat", "text/plain"),
    ("bcpio", "application/x-bcpio"),
    ("bin", "application/octet-stream"),
    ("bmp", "image/bmp"),
    ("c", "text/plain"),
    ("cdf", "application/x-netcdf"),
    ("cpio", "application/x-cpio"),
    ("csh", "application/x-csh"),
    ("css", "text/css"),
    ("csv", "text/csv"),
    ("dll", "application/octet-stream"),
    ("doc", "application/msword"),
    ("dot", "application/msword"),
    ("dvi", "application/x-dvi"),
    ("eml", "message/rfc822"),
    ("eps", "application/postscript"),
    ("etx", "text/x-setext"),
    ("exe", "application/octet-stream"),
    ("gif", "image/gif"),
    ("gtar", "application/x-gtar"),
    ("h", "text/plain"),
    ("h5", "application/x-hdf5"),
    ("hdf", "application/x-hdf"),
    ("heic", "image/heic"),
    ("heif", "image/heif"),
    ("htm", "text/html"),
    ("html", "text/html"),
    ("ico", "image/vnd.microsoft.icon"),
    ("ief", "image/ief"),
    ("jpe", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("jpg", "image/jpeg"),
    ("js", "text/javascript"),
    ("json", "application/json"),
    ("ksh", "text/plain"),
    ("latex", "application/x-latex"),
    ("loas", "audio/aac"),
    ("m1v", "video/mpeg"),
    ("m3u", "application/vnd.apple.mpegurl"),
    ("m3u8", "application/vnd.apple.mpegurl"),
    ("man", "application/x-troff-man"),
    ("markdown", "text/markdown"),
    ("md", "text/markdown"),
    ("me", "application/x-troff-me"),
    ("mht", "message/rfc822"),
    ("mhtml", "message/rfc822"),
    ("mif", "application/x-mif"),
    ("mjs", "text/javascript"),
    ("mov", "video/quicktime"),
    ("movie", "video/x-sgi-movie"),
    ("mp2", "audio/mpeg"),
    ("mp3", "audio/mpeg"),
    ("mp4", "video/mp4"),
    ("mpa", "video/mpeg"),
    ("mpe", "video/mpeg"),
    ("mpeg", "video/mpeg"),
    ("mpg", "video/mpeg"),
    ("ms", "application/x-troff-ms"),
    ("n3", "text/n3"),
    ("nc", "application/x-netcdf"),
    ("nq", "application/n-quads"),
    ("nt", "application/n-triples"),
    ("nws", "message/rfc822"),
    ("o", "application/octet-stream"),
    ("obj", "application/octet-stream"),
    ("oda", "application/oda"),
    ("opus", "audio/opus"),
    ("p12", "application/x-pkcs12"),
    ("p7c", "application/pkcs7-mime"),
    ("pbm", "image/x-portable-bitmap"),
    ("pdf", "application/pdf"),
    ("pfx", "application/x-pkcs12"),
    ("pgm", "image/x-portable-graymap"),
    ("pl", "text/plain"),
    ("png", "image/png"),
    ("pnm", "image/x-portable-anymap"),
    ("pot", "application/vnd.ms-powerpoint"),
    ("ppa", "application/vnd.ms-powerpoint"),
    ("ppm", "image/x-portable-pixmap"),
    ("pps", "application/vnd.ms-powerpoint"),
    ("ppt", "application/vnd.ms-powerpoint"),
    ("ps", "application/postscript"),
    ("pwz", "application/vnd.ms-powerpoint"),
    ("py", "text/x-python"),
    ("pyc", "application/x-python-code"),
    ("pyo", "application/x-python-code"),
    ("qt", "video/quicktime"),
    ("ra", "audio/x-pn-realaudio"),
    ("ram", "application/x-pn-realaudio"),
    ("ras", "image/x-cmu-raster"),
    ("rdf", "application/xml"),
    ("rgb", "image/x-rgb"),
    ("roff", "application/x-troff"),
    ("rst", "text/x-rst"),
    ("rtx", "text/richtext"),
    ("sgm", "text/x-sgml"),
    ("sgml", "text/x-sgml"),
    ("sh", "application/x-sh"),
    ("shar", "application/x-shar"),
    ("snd", "audio/basic"),
    ("so", "application/octet-stream"),
    ("src", "application/x-wais-source"),
    ("srt", "text/plain"),
    ("sv4cpio", "application/x-sv4cpio"),
    ("sv4crc", "application/x-sv4crc"),
    ("svg", "image/svg+xml"),
    ("swf", "application/x-shockwave-flash"),
    ("t", "application/x-troff"),
    ("tar", "application/x-tar"),
    ("tcl", "application/x-tcl"),
    ("tex", "application/x-tex"),
    ("texi", "application/x-texinfo"),
    ("texinfo", "application/x-texinfo"),
    ("tif", "image/tiff"),
    ("tiff", "image/tiff"),
    ("tr", "application/x-troff"),
    ("trig", "application/trig"),
    ("tsv", "text/tab-separated-values"),
    ("txt", "text/plain"),
    ("ustar", "application/x-ustar"),
    ("vcf", "text/x-vcard"),
    ("vtt", "text/vtt"),
    ("wasm", "application/wasm"),
    ("wav", "audio/x-wav"),
    ("webm", "video/webm"),
    ("webmanifest", "application/manifest+json"),
    ("wiz", "application/msword"),
    ("wsdl", "application/xml"),
    ("xbm", "image/x-xbitmap"),
    ("xlb", "application/vnd.ms-excel"),
    ("xls", "application/vnd.ms-excel"),
    ("xml", "text/xml"),
    ("xpdl", "application/xml"),
    ("xpm", "image/x-xpixmap"),
    ("xsl", "application/xml"),
    ("xwd", "image/x-xwindowdump"),
    ("zip", "application/zip"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compressed_files_keep_the_embedded_type_and_bad_site_tables_do_not_override_it() {
        assert_eq!(guess("diagram.svgz"), guess("diagram.svg"));
        assert_eq!(guess("archive.TGZ"), guess("archive.tar"));
        assert!(guess("Makefile").is_none());
        let dir = tempfile::tempdir().unwrap();
        let table = dir.path().join("mime.types");
        let mut types = HashMap::new();
        load_site(dir.path().to_str().unwrap(), &mut types);
        std::fs::write(&table, b"text/plain txt\n\xFF").unwrap();
        load_site(table.to_str().unwrap(), &mut types);
        assert!(types.is_empty());
        std::fs::write(
            &table,
            b"Image/SVG+XML SVG # leave comments out\ninvalid txt",
        )
        .unwrap();
        load_site(table.to_str().unwrap(), &mut types);
        assert_eq!(types.get("svg").unwrap(), "image/svg+xml");
        assert_eq!(types.len(), 1);
    }
}
