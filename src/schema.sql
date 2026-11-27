-- v3 仓库索引。新建和从分卷重建共用本文件。列顺序也被按位置读写的 SQL 使用。
CREATE TABLE objects (
    id   INTEGER PRIMARY KEY AUTOINCREMENT,
    key  BLOB NOT NULL UNIQUE CHECK(length(key) = 32),
    refs INTEGER NOT NULL CHECK(refs >= 0),
    kind INTEGER NOT NULL CHECK(kind BETWEEN 0 AND 4)
) STRICT;
-- refs 统计根、清单子项及差分父键的直接入边。零引用对象是级联回收的起点。
CREATE INDEX unused ON objects(id) WHERE refs = 0;

-- 路径提示可丢弃。root 可能已被回收，选择基线时须再次检查对象。
CREATE TABLE hints (
    path TEXT PRIMARY KEY,
    root BLOB NOT NULL
) WITHOUT ROWID;

CREATE TABLE packs (
    id    INTEGER PRIMARY KEY AUTOINCREMENT,
    bytes INTEGER NOT NULL CHECK(bytes >= 0)
) STRICT;

-- pos 指向帧头；len 仅算载荷。分卷保存实际字节，base 复写差分载荷前缀供审计。
CREATE TABLE frames (
    id         INTEGER PRIMARY KEY REFERENCES objects(id) ON DELETE CASCADE,
    size       INTEGER NOT NULL,
    codec      INTEGER NOT NULL,
    inner_size INTEGER NOT NULL,
    seal       BLOB NOT NULL,
    pack       INTEGER NOT NULL REFERENCES packs(id),
    pos        INTEGER NOT NULL,
    len        INTEGER NOT NULL,
    base       BLOB
) STRICT;
CREATE INDEX frame_pack ON frames(pack, pos);

CREATE TABLE snapshots (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    created       INTEGER NOT NULL,
    root          BLOB NOT NULL REFERENCES objects(key),
    seal          BLOB NOT NULL,
    kind          TEXT NOT NULL,
    note          TEXT NOT NULL,
    metadata_seal BLOB NOT NULL
) STRICT;
CREATE INDEX snapshot_roots ON snapshots(root);

CREATE TABLE prime_import_sources (
    source      TEXT PRIMARY KEY,
    fingerprint BLOB NOT NULL CHECK(length(fingerprint) = 32)
) STRICT, WITHOUT ROWID;
-- 删除目标快照后保留源版本行，snapshot=NULL 表示用户已删除该映射的快照。
CREATE TABLE prime_imports (
    source         TEXT NOT NULL REFERENCES prime_import_sources(source),
    source_id      INTEGER NOT NULL CHECK(source_id > 0),
    source_created INTEGER NOT NULL,
    snapshot       INTEGER UNIQUE REFERENCES snapshots(id),
    PRIMARY KEY(source, source_id)
) STRICT, WITHOUT ROWID;

-- 回执与仓库变更一起发布，服务进程重启后可据此确认请求结果。
CREATE TABLE service_receipts (
    request TEXT PRIMARY KEY,
    result  TEXT NOT NULL
) WITHOUT ROWID;
