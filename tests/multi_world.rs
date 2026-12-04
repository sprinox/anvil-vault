use anyhow::{Result, ensure};
use rusqlite::Connection;
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
};

fn cli(root: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_anvil-vault"))
        .current_dir(root)
        .args(args)
        .output()?;
    ensure!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?.trim_end().to_owned())
}
struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn serve(root: &Path, args: &[&str]) -> Result<Running> {
    let mut child = Running(
        Command::new(env!("CARGO_BIN_EXE_anvil-vault"))
            .args(["serve", "repo"])
            .args(args)
            .current_dir(root)
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().unwrap()).read_line(&mut line)?;
    ensure!(line.contains("\tready\t"), "{line}");
    Ok(child)
}
// 有效 MCA，两世界的区块内容不同，同一世界各版本只改时间戳。
fn region(world: u8, rev: u8) -> Vec<u8> {
    let mut raw = vec![0; 4096 * 3];
    raw[..4].copy_from_slice(&513u32.to_be_bytes());
    raw[4096] = rev;
    raw[8192..8196].copy_from_slice(&3601u32.to_be_bytes());
    raw[8196] = 3;
    let mut state = 1 + u32::from(world);
    for byte in &mut raw[8197..11797] {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        *byte = state as u8;
    }
    raw
}
#[test]
fn rollback_branch_uses_target_in_each_world_after_restart() -> Result<()> {
    for mode in ["staged", "in-place"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let names = ["world", "other"];
        for name in names {
            fs::create_dir_all(root.join(name).join("region"))?;
            // 小世界使用 store。扩大逻辑数据量以覆盖真实的整区差分编码。
            fs::File::create(root.join(name).join("padding"))?.set_len(6 << 20)?;
        }
        cli(root, &["init", "repo"])?;
        fs::write(
            root.join("repo/vault.conf"),
            format!("rollback_mode={mode}\nmca_min_world_mib=1\n"),
        )?;
        fs::write(root.join("server.properties"), "keep")?;
        let run = |args: &[&str]| cli(root, &[&["ctl", "repo"][..], args].concat());
        let mut first = serve(root, &["world", "--world", "other"])?;
        let info = run(&["world-info"])?;
        let inst = info.split('\t').nth(1).unwrap();
        let submit = |id: &str, phase: &str, op: &[&str]| -> Result<String> {
            run(&[&["world-submit", inst, id, phase][..], op].concat())?;
            let reply = run(&["world-wait", inst, id, "10000"])?;
            ensure!(reply.contains("\tdone\t"), "{reply}");
            run(&["world-release", inst, id])?;
            Ok(reply)
        };
        let db = Connection::open(root.join("repo/vault.db"))?;
        let hints = || -> Result<BTreeMap<String, Vec<u8>>> {
            Ok(db
                .prepare("SELECT path,root FROM hints")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?)
        };
        let write = |version| -> Result<()> {
            for (i, name) in names.iter().enumerate() {
                fs::write(
                    root.join(name).join("region/r.0.0.mca"),
                    region(i as u8, version),
                )?;
            }
            Ok(())
        };
        let mut target = BTreeMap::new();
        for i in 1..=3 {
            write(i)?;
            submit(&format!("b{i}"), "saved", &["backup"])?;
            if i == 2 {
                target = hints()?;
            }
        }
        assert_eq!(target.len(), 2);
        assert_ne!(hints()?, target);
        submit("back", "stopped", &["rollback", "2"])?;
        assert_eq!(hints()?, target);
        for (i, name) in names.iter().enumerate() {
            assert_eq!(
                fs::read(root.join(name).join("region/r.0.0.mca"))?,
                region(i as u8, 2)
            );
        }
        run(&["stop"])?;
        assert!(first.0.wait()?.success());
        let mut next = serve(root, &[inst, "--resume"])?;
        // 缺少一个世界时不能发布部分快照，也不能覆盖已恢复的基准。
        fs::rename(root.join("other"), root.join("paused"))?;
        run(&["world-submit", inst, "missing", "saved", "backup"])?;
        assert!(run(&["world-wait", inst, "missing", "10000"])?.contains("\tfailed\t"));
        run(&["world-release", inst, "missing"])?;
        fs::rename(root.join("paused"), root.join("other"))?;
        assert_eq!(hints()?, target);
        write(5)?;
        assert!(submit("next", "saved", &["backup"])?.ends_with("\t5"));
        for (path, key) in hints()? {
            let base: Vec<u8> = db.query_one(
                "SELECT base FROM frames JOIN objects USING(id) WHERE key=?",
                [key],
                |r| r.get(0),
            )?;
            assert_eq!(base, target[&path]);
        }
        assert_eq!(fs::read_to_string(root.join("server.properties"))?, "keep");
        run(&["stop"])?;
        assert!(next.0.wait()?.success());
        cli(root, &["verify", "repo"])?;
        for (id, rev) in [("4", 3), ("5", 5)] {
            cli(root, &["restore", "repo", id, id])?;
            assert_eq!(fs::read_dir(root.join(id))?.count(), 2);
            for (i, name) in names.iter().enumerate() {
                assert_eq!(
                    fs::read(root.join(id).join(name).join("region/r.0.0.mca"))?,
                    region(i as u8, rev)
                );
            }
        }
    }
    Ok(())
}

#[test]
fn offline_group_rejects_name_collisions_and_overlaps_before_publication() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    for name in ["world/child", "another/WORLD", "end"] {
        fs::create_dir_all(root.join(name))?;
    }
    cli(root, &["init", "repo"])?;
    for bad in ["another/WORLD", "world/child", "repo", "absent"] {
        assert!(cli(root, &["backup", "repo", "world", "--world", bad]).is_err());
    }
    assert_eq!(
        cli(
            root,
            &["backup", "repo", "world", "--world", "end", "--strict"]
        )?,
        "1"
    );
    cli(root, &["restore", "repo", "1", "export"])?;
    assert!(root.join("export/world/child").is_dir() && root.join("export/end").is_dir());
    Ok(())
}
