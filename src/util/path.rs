use std::{ cmp, fmt, io };
use std::ffi::OsStr;
use std::path::{ Path, PathBuf };
use icu_collator::Collator;


pub fn file_name_cmp(collator: &Collator, x: &OsStr, y: &OsStr) -> cmp::Ordering {
    collator.as_borrowed().compare_utf8(x.as_encoded_bytes(), y.as_encoded_bytes())
}

pub fn dir(path: &Path) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    if path.is_dir() {
        Ok(path)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "path not a directory"
        ))
    }
}

pub struct EscapePath<'a>(pub &'a str);

impl fmt::Display for EscapePath<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use std::fmt::Write;
        use bstr::ByteSlice;

        let s = self.0.as_bytes();

        if s.find_byteset(r#"#$&()|\;"'<> "#).is_none()
            && !self.0.chars().any(char::is_whitespace)
        {
            f.write_str(self.0)?;
        } else if s.find_byte(b'\'').is_none() {
            f.write_char('\'')?;
            f.write_str(self.0)?;
            f.write_char('\'')?;
        } else {
            f.write_char('"')?;
            for c in s.chars() {
                match c {
                    '"' => f.write_str(r#"\""#)?,
                    '$' => f.write_str(r#"\$"#)?,
                    '\\' => f.write_str(r#"\\"#)?,
                    c => f.write_char(c)?
                }
            }
            f.write_char('"')?;
        }

        Ok(())
    }
}
