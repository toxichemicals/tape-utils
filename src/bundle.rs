use crate::util::walk_files;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const SKIP_LIBS: &[&str] = &[
    "libc.so", "libm.so", "libdl.so", "libpthread.so", "librt.so", "ld-linux", "linux-vdso",
];

/// Shell snippet (run on the remote host in --deploy mode) that does the same job as `bundle_dependencies`.
/// `@FINAL@` is replaced with the final directory name.
pub const REMOTE_BUNDLE_SCRIPT: &str = r#"FINAL_DIR=$(find . -type d -name '@FINAL@' | head -n 1)
if [ -z "$FINAL_DIR" ]; then
  echo 'ERROR: Could not find final directory "@FINAL@".'
  exit 1
fi
mkdir -p "$FINAL_DIR/usr/lib"

find "$FINAL_DIR" -type f -not -path "$FINAL_DIR/usr/lib/*" | while read -r f; do
  if [ "$(head -c4 "$f" 2>/dev/null | od -An -c | tr -d ' \n')" = '177ELF' ]; then
    echo "Inspecting binary: $f"
    ldd "$f" 2>/dev/null | grep '=>' | while read -r line; do
      lib_name=$(echo "$line" | awk '{print $1}')
      lib_path=$(echo "$line" | awk '{print $3}')
      case "$lib_name" in
        libc.so*|libm.so*|libdl.so*|libpthread.so*|librt.so*|ld-linux*|linux-vdso*) continue ;;
      esac
      if [ -f "$lib_path" ] && [ ! -f "$FINAL_DIR/usr/lib/$lib_name" ]; then
        echo "  -> Bundling dependency: $lib_path"
        cp -f "$lib_path" "$FINAL_DIR/usr/lib/"
      fi
    done
  fi
done
echo "Final bundled libraries:"
ls -la "$FINAL_DIR/usr/lib" || true
"#;

pub const REMOTE_PACK_SCRIPT: &str = r#"FINAL_DIR=$(find . -type d -name '@FINAL@' | head -n 1)
if [ -z "$FINAL_DIR" ]; then
  echo 'Error: Final dir not found'
  exit 1
fi
rm -f '@PKG@.tar.zst'
tar --zstd -C "$FINAL_DIR" --transform='s|^\./||' -cf '@PKG@.tar.zst' .
"#;

pub fn find_final_dir(base: &Path, final_val: &str) -> PathBuf {
    let direct = base.join(final_val);
    if direct.is_dir() {
        return direct;
    }
    if let Ok(rd) = fs::read_dir(base) {
        for entry in rd.flatten() {
            let child = entry.path();
            if child.is_dir() {
                let nested = child.join(final_val);
                if nested.is_dir() {
                    return nested;
                }
            }
        }
    }
    direct
}

fn is_elf(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else { return false };
    let mut buf = [0u8; 4];
    f.read_exact(&mut buf).is_ok() && buf == [0x7f, b'E', b'L', b'F']
}

/// Copies shared-library dependencies of every ELF file in `final_dir` into `final_dir/usr/lib`.
pub fn bundle_dependencies(final_dir: &Path) -> Result<(), String> {
    if !final_dir.is_dir() {
        println!(
            "  -> Warning: Final directory '{}' does not exist. Skipping dependency bundling.",
            final_dir.display()
        );
        return Ok(());
    }

    let lib_dir = final_dir.join("usr").join("lib");
    fs::create_dir_all(&lib_dir).map_err(|e| e.to_string())?;

    let mut files = vec![];
    walk_files(final_dir, &mut files);

    for path in files {
        if path.starts_with(&lib_dir) || !is_elf(&path) {
            continue;
        }
        let out = Command::new("ldd")
            .arg(&path)
            .stderr(Stdio::null())
            .output();
        let Ok(out) = out else { continue };
        if !out.status.success() {
            continue;
        }
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let Some((_, rhs)) = line.split_once("=>") else { continue };
            let Some(lib_path) = rhs.split_whitespace().next() else { continue };
            if !lib_path.starts_with('/') {
                continue;
            }
            let lib_path = Path::new(lib_path);
            let Some(name) = lib_path.file_name().and_then(|n| n.to_str()) else { continue };
            if SKIP_LIBS.iter().any(|p| name.starts_with(p)) {
                continue;
            }
            let dest = lib_dir.join(name);
            if lib_path.exists() && !dest.exists() {
                fs::copy(lib_path, &dest).map_err(|e| format!("copy {}: {}", lib_path.display(), e))?;
                println!("  -> Bundled dependency: {} -> {}", lib_path.display(), dest.display());
            }
        }
    }
    Ok(())
}
