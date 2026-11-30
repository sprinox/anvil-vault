# Anvil Vault Prime Import Test Package

Windows x64 test build for importing a complete Prime Backup v4 history.

## Contents

- `anvil-vault.exe`: repository engine and CLI.
- `anvil-prime-import.exe`: resumable history importer and report generator.
- `SHA256SUMS.txt`: SHA-256 checksums for the executables and this README.

The package does not contain Prime Backup or any world data. The importer reads the Prime Backup v4 database and its `blobs/` and `packs/` directories directly. No Python, `PrimeBackup.pyz`, or Prime Backup dependencies are required on the target PC.

## Run

Stop Prime Backup/MCDR and let its database close normally. The source must be Prime Backup schema v4 and must not have a `prime_backup.db-wal` or `prime_backup.db-journal` sidecar. Initialize a new, empty Anvil Vault repository, then run the importer:

```powershell
.\anvil-vault.exe init 'D:\AnvilVault\test-repo'
.\anvil-prime-import.exe `
  --repo 'D:\AnvilVault\test-repo' `
  --source 'D:\prime_backup\pb_files' `
  --report-json 'D:\reports\prime-import.json'
```

Keep the source and repository in separate, disjoint directories. Do not run Prime Backup or another writer against either tree during import. A failed or interrupted run can be resumed with the same arguments; keep the sibling `test-repo.prime-import-state` file, and do not move the destination or change its snapshot history between runs. Once verification succeeds, the source, reports and checkpoint are not needed to use the native repository. Previous test repositories are not upgraded; initialize a fresh destination.

## Reports

The importer writes JSON and CSV reports beside the repository. Their names include the source database fingerprint. Pass `--report-json 'D:\reports\import.json'` to choose another JSON path; the CSV uses the same basename.

Reports include the Prime storage tree's file count and logical bytes, each imported version's file/directory counts and logical bytes, source bytes read, bytes decoded, cache hits, import wall time and MiB/s, verification time, final repository file count and logical bytes, snapshot/object counts, total elapsed time, and an estimated history-to-repository size comparison. Reports are checkpointed as versions finish and include partial failure details.

The history size is the sum of logical file sizes across every imported version. Repository size is the sum of logical file sizes in the final repository directory, including its database and configuration. The comparison is useful for evaluating compression and deduplication, but it is not physical disk allocation accounting. Source inventory scans names and metadata only; it does not hash or read pack contents. Blob and chunk payloads are verified as they are imported.

For format limits and migration caveats, see `docs/PRIME_IMPORT.md` in the source repository.
