use std::{
    collections::HashSet,
    fs::File,
    io::{self, ErrorKind, Read},
};

pub use helmr_protocol::workspace::valid_host;

/// Read literal aliases declared in the user's SSH config without evaluating
/// Include, Match exec or any other directive. OpenSSH resolves them on login.
pub fn ssh_hosts() -> io::Result<Vec<String>> {
    let home = std::env::home_dir().ok_or_else(|| io::Error::other("找不到用户目录"))?;
    let path = home.join(".ssh/config");
    match path.metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
        Ok(meta) if !meta.is_file() => return Err(io::Error::other("不是普通文件")),
        _ => {}
    }
    const LIMIT: u64 = 1024 * 1024;
    let mut bytes = Vec::new();
    File::open(path)?.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(io::Error::other("SSH 配置超过 1 MiB"));
    }
    Ok(aliases(&String::from_utf8_lossy(&bytes)))
}

fn aliases(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut aliases = vec![];
    for line in text.lines() {
        let Some((key, args)) = line.trim_start().split_once([' ', '\t', '=']) else {
            continue;
        };
        if !key.eq_ignore_ascii_case("host") {
            continue;
        }
        let args = args.trim_start();
        let mut rest = args.strip_prefix('=').unwrap_or(args).trim_start();
        while !rest.is_empty() && !rest.starts_with('#') {
            let alias;
            if let Some(quoted) = rest.strip_prefix('"') {
                let Some((name, tail)) = quoted.split_once('"') else {
                    break;
                };
                if !tail.is_empty() && !tail.starts_with([' ', '\t', '#']) {
                    break;
                }
                alias = name;
                rest = tail.trim_start();
            } else {
                let end = rest.find([' ', '\t', '#']).unwrap_or(rest.len());
                alias = &rest[..end];
                rest = rest[end..].trim_start();
            }
            if valid_host(alias) && !alias.contains('@') && seen.insert(alias.to_ascii_lowercase())
            {
                aliases.push(alias.to_owned());
            }
        }
    }
    aliases
}

#[test]
fn only_literal_ssh_aliases() {
    let config = r#"
        # Host skipped
        Host = "build" dev *.example.org !ignored # test
          HostName internal.example.org
          User private
        Match exec "echo Host skipped"
        HOST=DEV "not a name" staging
        Host * ? -unsafe
        Include config.d/*
    "#;
    assert_eq!(aliases(config), ["build", "dev", "staging"]);
    assert!(valid_host("dev@build.example.org"));
    for invalid in [
        "@build",
        "dev@",
        "ssh dev",
        "dev@@build",
        "host:22",
        "dev@-o",
    ] {
        assert!(!valid_host(invalid));
    }
}
