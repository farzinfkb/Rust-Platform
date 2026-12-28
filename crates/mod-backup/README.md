# mod-backup

A daily encrypted database backup sent to a Telegram chat or a Dropbox folder. The crate documentation covers setup and
operation; this page covers getting the data back.

A day on which no server is up at `BACKUP_HOUR_UTC` has no backup: missed runs are not made up for.

The module does not test its own backups: nothing on the server can, because the private key is not
there. Restore one into a scratch database after the first setup and at regular intervals.

## What arrives

`pg_dump --format=custom`, then gzip, then [age](https://age-encryption.org), cut into parts:

```text
db-<instance>-<YYYYMMDDTHHMMSSZ>.dump.gz.age.part001
db-<instance>-<YYYYMMDDTHHMMSSZ>.dump.gz.age.part002
...
```

Every caption has the part number, the number of parts, and the SHA-256 of the **whole encrypted
file** (the parts joined), the same in all parts of one run. The staff list
(`GET /api/v1/admin/backups`) shows the same checksum and number of parts. In a Dropbox folder there are no
captions: take both from that list. The error codes `telegram_unreachable` and `telegram_rejected` stand for whatever
destination the backup has.

An `EncryptedExport` arrives the same way, as `<name>.gz.age.part001` and so on. Steps 1 to 4 below get it
back; its checksum is in the `ExportReport` that the application kept.

`pg_dump` on the server must have the major version of the database or a newer one. An older one refuses:
every run then ends with `dump_failed` and exit code 1 in the log.

An `UNLOGGED` table is dumped without its rows, so it is empty after a restore.

## Restore

Needed: `age`, `gunzip`, the private key that belongs to `BACKUP_AGE_RECIPIENT`, and `pg_restore` of
the same major version as the `pg_dump` that made the backup, or newer.

1. Download all parts of one run into an empty private directory. Rename files the
   Telegram client renamed. A part can arrive twice, when the answer to its upload was lost: keep one
   file per part number, as many as the caption says.

   ```sh
   umask 077
   mkdir restore && cd restore
   ```

2. Set the common name (without `.partNNN`) and the checksum from a caption:

   ```sh
   name=db-production-20261214T010000Z.dump.gz.age
   sha256=<64 hex digits from the caption>
   ```

3. Join the parts and check the result. Go on only if it prints `OK`: a missing or damaged part
   shows here. (On a system without `sha256sum`, use `shasum -a 256 -c -`.)

   ```sh
   cat "$name".part* > "$name"
   echo "$sha256  $name" | sha256sum -c -
   ```

   From 1,000 parts on, `*` no longer sorts by number; join with
   `printf '%s\n' "$name".part* | sort -V | xargs cat > "$name"`.

4. Decrypt and decompress:

   ```sh
   age --decrypt --identity /path/to/key.txt --output "${name%.age}" "$name"
   gunzip "${name%.age}"
   ```

5. Restore into a **new, empty** database, never over the live one. The usual `PG*` variables or
   `--host`, `--port` and `--username` choose the server.

   ```sh
   createdb restored
   pg_restore --exit-on-error --no-owner --no-privileges --dbname=restored "${name%.gz.age}"
   ```

   `--no-owner` and `--no-privileges` leave everything with the restoring user; drop them if the
   roles of the original server exist and should be kept.

6. Compare a few row counts with what you expect, then point the app at the new database or drop it.
   Delete the directory: from step 4 on it holds the data unencrypted.
