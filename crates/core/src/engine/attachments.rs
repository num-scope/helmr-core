//! One in-progress upload per authenticated connection. File names are never
//! interpreted as paths. Abandoned partial files disappear with the connection.
use super::*;
use base64::{Engine as _, prelude::BASE64_STANDARD};
use helmr_protocol::{MAX_UPLOAD, UPLOAD_CHUNK};
use std::{fs, io::Write, path::Path};

pub(super) struct Upload {
    dir: PathBuf,
    file: fs::File,
    name: String,
    size: usize,
    committed: bool,
}
impl Drop for Upload {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(self.dir.join(&self.name));
            let _ = fs::remove_dir(&self.dir);
        }
    }
}

fn start(root: &Path, name: String) -> std::io::Result<Upload> {
    let dir = root.join(id());
    let builder = &mut fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(builder, 0o700);
    builder.create(&dir)?;
    let file = helmr_protocol::private_file()
        .write(true)
        .create_new(true)
        .open(dir.join(&name))
        .inspect_err(|_| {
            let _ = fs::remove_dir(&dir);
        })?;
    Ok(Upload {
        dir,
        file,
        name,
        size: 0,
        committed: false,
    })
}

pub(super) fn receive(
    slot: &mut Option<Upload>,
    root: &Path,
    name: String,
    offset: usize,
    data: String,
    last: bool,
) -> Reply {
    let previous = slot.take();
    if name.len() > 255
        || name.contains(char::is_control)
        || cfg!(windows) && name.contains(':')
        || Path::new(&name).file_name() != Some(name.as_ref())
        || data.len() > UPLOAD_CHUNK.div_ceil(3) * 4
    {
        return Err(invalid("附件名称或分块大小无效"));
    }
    let bytes = BASE64_STANDARD
        .decode(data)
        .map_err(|_| invalid("附件编码无效"))?;
    if bytes.len() > UPLOAD_CHUNK
        || (!last && bytes.is_empty())
        || offset.saturating_add(bytes.len()) > MAX_UPLOAD
    {
        return Err(invalid("附件过大或分块无效"));
    }
    let storage = |e: std::io::Error| failure("storage", &e.to_string());
    let mut upload = if offset == 0 {
        crate::private_dir(root).map_err(|e| failure("storage", &e.to_string()))?;
        start(root, name).map_err(storage)?
    } else {
        previous
            .filter(|p| p.name == name && p.size == offset)
            .ok_or_else(|| invalid("附件分块不连续"))?
    };
    upload.file.write_all(&bytes).map_err(storage)?;
    upload.size += bytes.len();
    let size = upload.size;
    if last {
        upload.file.sync_all().map_err(storage)?;
        upload.committed = true;
        Ok(json!({"offset":size,"path":upload.dir.join(&upload.name)}))
    } else {
        *slot = Some(upload);
        Ok(json!({"offset":size}))
    }
}
