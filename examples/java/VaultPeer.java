import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HexFormat;
import java.util.Locale;
import java.nio.ByteBuffer;
import java.nio.CharBuffer;
import java.util.List;
import java.util.concurrent.FutureTask;
import java.util.Set;
import java.util.concurrent.TimeUnit;

/** Single logical world owner. Call from one manager thread outside the game tick loop. */
public final class VaultPeer {
    public enum BackupKind { AUTOMATIC, MANUAL }
    public interface World {
        void saveOff() throws Exception;
        void saveAllFlushAndWait() throws Exception;
        void saveOn() throws Exception;
        Process serverProcess(); // The actual JVM, not a shell/wrapper.
        void requestStop() throws Exception;
        void startServer() throws Exception;
    }
    private static final Set<String> BACKUPS = Set.of("backup", "backup-strict", "backup-full", "backup-full-strict", "backup-live", "backup-live-strict");
    private enum Phase { IDLE, HALTED, SUBMIT, WAIT, RELEASE }
    interface Transport { String call(String... args) throws Exception; }
    private final Transport transport;
    private final String instance;
    private final World world;
    private Phase phase = Phase.IDLE;
    private String id, op, prerequisite;
    private long target;
    public record Completion(long snapshot, long protection) {}
    public record Snapshot(long id, long created, String kind, String note) {}
    public record SnapshotPage(long nextCursor, boolean more, List<Snapshot> snapshots) {}
    public record AdminStatus(String id, String operation, String state, String result) {}
    private Completion receipt;

    /** Pin the instance printed by ctl REPO world-info in the manager's configuration. */
    public VaultPeer(Path exe, Path repo, String instance, World world) {
        this(instance, world, args -> {
            // 解除回滚阻断需要独占已停止的服务，只在本机恢复工具里执行。
            if (args.length == 4 && args[0].equals("admin") && args[2].equals("resolve-rollback")) {
                return execute(List.of(exe.toString(), "ctl", repo.toString(), args[0], args[1], args[2], args[3]));
            }
            try { return socketCall(repo, args); }
            catch (java.net.ConnectException e) {
                if (args.length == 3 && args[0].equals("admin") && args[2].equals("health"))
                    return execute(List.of(exe.toString(), "ctl", repo.toString(), args[0], args[1], args[2]));
                throw e;
            }
        });
    }
    private static String socketCall(Path repo, String... args) throws Exception {
        for (String arg : args) if (arg.indexOf(0) >= 0) throw new IOException("NUL in IPC argument");
        byte[] request = String.join("\0", args).getBytes(StandardCharsets.UTF_8);
        if (request.length == 0 || request.length > 65536) throw new IOException("invalid IPC request size");
        var address = java.net.UnixDomainSocketAddress.of(repo.toAbsolutePath().normalize().resolve("service.sock"));
        try (var channel = java.nio.channels.SocketChannel.open(java.net.StandardProtocolFamily.UNIX)) {
            var task = new FutureTask<String>(() -> {
                channel.connect(address);
                var out = new java.io.DataOutputStream(java.nio.channels.Channels.newOutputStream(channel));
                out.writeInt(request.length);
                out.write(request);
                var in = new java.io.DataInputStream(java.nio.channels.Channels.newInputStream(channel));
                int size = in.readInt();
                if (size < 1 || size > (4 << 20)) throw new IOException("invalid IPC reply size");
                int status = in.readUnsignedByte();
                byte[] data = new byte[size - 1];
                in.readFully(data);
                String text = StandardCharsets.UTF_8.newDecoder().decode(ByteBuffer.wrap(data)).toString();
                if (status != 0) throw new IOException(status == 1 ? text : "invalid IPC status");
                return text;
            });
            var thread = new Thread(task, "anvil-uds");
            thread.setDaemon(true);
            thread.start();
            try { return task.get(45, TimeUnit.SECONDS); }
            catch (java.util.concurrent.ExecutionException e) {
                if (e.getCause() instanceof Exception cause) throw cause;
                throw e;
            }
        }
    }
    private static String execute(List<String> argv) throws Exception {
        var process = new ProcessBuilder(argv).redirectError(ProcessBuilder.Redirect.INHERIT).start();
        // A large page can fill the pipe long before ctl exits. Drain it while waiting.
        final int maxBytes = 4 << 20;
        var reader = new FutureTask<>(() -> {
            try (var out = process.getInputStream()) {
                byte[] response = out.readNBytes(maxBytes + 1);
                if (response.length > maxBytes) throw new IOException("ctl response too large");
                return StandardCharsets.UTF_8.newDecoder().decode(ByteBuffer.wrap(response)).toString();
            }
        });
        var thread = new Thread(reader, "anvil-ctl-output");
        thread.setDaemon(true);
        thread.start();
        try {
            if (!process.waitFor(45, TimeUnit.SECONDS)) throw new IOException("vault command timeout");
            if (process.exitValue() != 0) throw new IOException("vault rejected " + argv.get(1));
            return reader.get(5, TimeUnit.SECONDS);
        } finally { if (process.isAlive()) process.destroyForcibly(); }
    }
    public static void initialize(Path exe, Path repo) throws Exception {
        execute(List.of(exe.toAbsolutePath().toString(), "init", repo.toAbsolutePath().toString()));
    }
    /** Read once at setup, then persist the chosen instance in manager configuration. */
    public static String discoverInstance(Path exe, Path repo) throws Exception {
        String line = socketCall(repo, "world-info");
        String[] f = line.stripTrailing().split("\t", -1);
        if (f.length != 6 || !f[0].equals("AVP2") || !f[1].matches("[0-9a-f]{32}")
                || !f[2].equals("-") || !f[3].equals("info") || !f[4].equals("info")) throw new IOException("invalid instance reply");
        return f[1];
    }
    public static long startBackend(Path exe, Path repo, Path world, boolean allowRollback) throws Exception {
        var args = new ArrayList<>(List.of(exe.toAbsolutePath().toString(), "start", repo.toAbsolutePath().toString(), world.toAbsolutePath().toString()));
        if (!allowRollback) args.add("--no-rollback");
        String[] f = execute(args).stripTrailing().split("\t", -1);
        if (f.length != 4 || !f[0].equals("AV1") || !f[1].equals("-") || !f[2].equals("ready")) throw new IOException("missing startup receipt");
        return positive(f[3]);
    }
    VaultPeer(String instance, World world, Transport transport) {
        if (!instance.matches("[0-9a-f]{32}")) throw new IllegalArgumentException("invalid vault instance");
        this.instance = instance; this.world = world; this.transport = transport;
    }
    private String[] message(String job, String operation, String... args) throws Exception {
        String[] f = messageForJob(job, args);
        if (!f[3].equals(operation)) throw new IOException("mismatched operation");
        return f;
    }
    private static String unescape(String value) throws IOException {
        var out = new StringBuilder(value.length());
        for (int i = 0; i < value.length(); i++) {
            char c = value.charAt(i);
            if (c != '%') { out.append(c); continue; }
            if (i + 2 >= value.length()) throw new IOException("invalid AVP2 escape");
            String code = value.substring(i + 1, i + 3);
            out.append(switch (code) {
                case "25" -> "%";
                case "09" -> "\t";
                case "0D" -> "\r";
                case "0A" -> "\n";
                default -> throw new IOException("invalid AVP2 escape");
            });
            i += 2;
        }
        return out.toString();
    }
    private String[] messageForJob(String job, String... args) throws Exception {
        String line = transport.call(args).replaceFirst("\\r?\\n\\z", "");
        String[] f = line.split("\t", -1);
        if (line.contains("\n") || line.contains("\r") || f.length != 6 || !f[0].equals("AVP2")
                || !f[1].equals(instance) || !f[2].equals(job)) throw new IOException("mismatched AVP2 response");
        f[5] = unescape(f[5]);
        return f;
    }
    private void begin(String job, String operation, long snapshot, String after) throws Exception {
        if (phase != Phase.IDLE) throw new IllegalStateException("world request pending");
        if (!job.matches("[A-Za-z0-9_-]{1,64}") || job.equals("-")) throw new IllegalArgumentException("invalid request ID");
        if (after != null && (!after.matches("[A-Za-z0-9_-]{1,64}") || after.equals("-") || after.equals(job))) throw new IllegalArgumentException("invalid prerequisite ID");
        String[] info = snapshot == 0 ? message("-", "info", "world-info")
                : message("-", "rollback-check", "world-info", instance, "rollback");
        if (!info[4].equals("info") || !info[5].equals("-")) throw new IllegalStateException("recover previous world request first");
        id = job; op = operation; prerequisite = after; target = snapshot; receipt = null;
        phase = Phase.HALTED; // A partially executed lifecycle callback must not be replayed.
    }
    /** Use a new durable request ID (e.g. UUID) for each logical operation. */
    public void backup(String job, String mode) throws Exception {
        backup(job, mode, BackupKind.MANUAL, "");
    }
    public void backup(String job, String mode, BackupKind kind, String note) throws Exception {
        backup(job, mode, kind, note, null);
    }
    public void backup(String job, String mode, BackupKind kind, String note, String after) throws Exception {
        if (!BACKUPS.contains(mode)) throw new IllegalArgumentException("invalid backup mode");
        var bytes = StandardCharsets.UTF_8.newEncoder().encode(CharBuffer.wrap(note));
        if (bytes.remaining() > 4096) throw new IllegalArgumentException("note exceeds 4096 UTF-8 bytes");
        byte[] raw = new byte[bytes.remaining()];
        bytes.get(raw);
        String type = kind.name().toLowerCase(Locale.ROOT);
        String operation = kind == BackupKind.MANUAL && raw.length == 0 ? mode
                : mode + " " + type + " " + (raw.length == 0 ? "-" : HexFormat.of().formatHex(raw));
        begin(job, operation, 0, after);
        world.saveOff(); world.saveAllFlushAndWait();
        phase = Phase.SUBMIT;
        submit();
    }
    /** Run in a launcher which survives stop; disable automatic server restarts first. */
    public void rollback(String job, long snapshot) throws Exception {
        rollback(job, snapshot, null);
    }
    public void rollback(String job, long snapshot, String after) throws Exception {
        if (snapshot <= 0) throw new IllegalArgumentException("invalid target");
        begin(job, "rollback " + snapshot, snapshot, after);
        Process server = world.serverProcess();
        if (server.isAlive()) world.requestStop();
        if (server.waitFor() != 0) throw new IOException("game JVM did not stop cleanly; rollback not submitted");
        phase = Phase.SUBMIT;
        submit();
    }
    private void submit() throws Exception {
        var args = new ArrayList<>(List.of("world-submit", instance, id, target == 0 ? "saved" : "stopped"));
        args.addAll(List.of(op.split(" ")));
        if (prerequisite != null) args.addAll(List.of("--after", prerequisite));
        message(id, op, args.toArray(String[]::new));
        phase = Phase.WAIT;
    }

    private static Snapshot parseSnapshot(String row) throws IOException {
        String[] f = row.split("\t", -1);
        if (f.length != 4 || !List.of("manual", "automatic", "rollback-protection", "imported").contains(f[2]))
            throw new IOException("invalid snapshot record");
        try {
            return new Snapshot(positive(f[0]), Long.parseLong(f[1]), f[2],
                    StandardCharsets.UTF_8.newDecoder().decode(ByteBuffer.wrap(HexFormat.of().parseHex(f[3]))).toString());
        } catch (IllegalArgumentException e) { throw new IOException("invalid snapshot record", e); }
    }
    public SnapshotPage listSnapshots(long cursor, int limit) throws Exception {
        if (cursor < 0 || limit < 1 || limit > 256) throw new IllegalArgumentException("invalid snapshot page");
        String[] m = message("" + cursor, "list", "world-list", instance, Long.toString(cursor), Integer.toString(limit));
        if (!m[4].equals("done")) throw new IOException("snapshot listing failed: " + m[4]);
        String[] lines = m[5].split("\n", -1);
        boolean more = !lines[0].equals("-");
        long next = more ? positive(lines[0]) : -1;
        var snapshots = new ArrayList<Snapshot>();
        long last = cursor;
        for (int i = 1; i < lines.length; i++) {
            Snapshot item = parseSnapshot(lines[i]);
            if (item.id() <= last) throw new IOException("snapshot IDs out of order");
            last = item.id();
            snapshots.add(item);
        }
        if (snapshots.size() > limit || (more && (snapshots.size() != limit || next != last))) throw new IOException("invalid page cursor");
        return new SnapshotPage(next, more, List.copyOf(snapshots));
    }
    public Snapshot getSnapshot(long snapshotId) throws Exception {
        if (snapshotId <= 0) throw new IllegalArgumentException("invalid snapshot ID");
        String id = Long.toString(snapshotId);
        String[] m = message(id, "snapshot", "world-snapshot", instance, id);
        if (!m[4].equals("done")) throw new IOException("snapshot query failed: " + m[4]);
        Snapshot result = parseSnapshot(m[5]);
        if (result.id() != snapshotId) throw new IOException("snapshot ID mismatch");
        return result;
    }
    private static AdminStatus status(String[] response) {
        return new AdminStatus(response[2], response[3], response[4], response[5]);
    }
    public AdminStatus submitMaintenance(String job, String... operation) throws Exception {
        return submitAfter(job, null, operation);
    }
    public AdminStatus submitAfter(String job, String prerequisite, String... operation) throws Exception {
        if (operation.length == 0) throw new IllegalArgumentException("missing maintenance operation");
        String expected = String.join(" ", operation);
        if (expected.equals("list")) expected = "list 0";
        var args = new ArrayList<>(List.of("world-admin-submit", instance, job));
        args.addAll(List.of(operation));
        if (prerequisite != null) args.addAll(List.of("--after", prerequisite));
        return status(message(job, expected, args.toArray(String[]::new)));
    }
    /** Can be used after Java restarts with the original job ID. */
    public AdminStatus stepMaintenance(String job, int waitMillis) throws Exception {
        if (waitMillis < 0 || waitMillis > 30000) throw new IllegalArgumentException("waitMillis must be 0..30000");
        return status(messageForJob(job, "world-admin-wait", instance, job, Integer.toString(waitMillis)));
    }
    public record ControlReply(String id, String state, String result) {}
    private static ControlReply controlReply(String line) throws IOException {
        String[] f = line.split("\t", -1);
        if (f.length != 4 || !f[0].equals("AV1")) throw new IOException("invalid control response");
        return new ControlReply(f[1], f[2], unescape(f[3]));
    }
    private ControlReply control(String id, String... args) throws Exception {
        var cmd = new ArrayList<>(List.of("admin", instance));
        cmd.addAll(List.of(args));
        var reply = controlReply(transport.call(cmd.toArray(String[]::new)).replaceFirst("\\r?\\n\\z", ""));
        if (!reply.id().equals(id)) throw new IOException("control ID mismatch");
        return reply;
    }
    public ControlReply health() throws Exception { return control("-", "health"); }
    public ControlReply cancel(String job) throws Exception { return control(job, "cancel", job); }
    /** Operator has selected and verified the actual world directory with the service stopped. */
    public ControlReply resolveRollback(String job) throws Exception { return control(job, "resolve-rollback", job); }
    public List<ControlReply> jobs() throws Exception {
        var replies = new ArrayList<ControlReply>();
        for (String line : transport.call("admin", instance, "jobs").lines().toList()) replies.add(controlReply(line));
        return List.copyOf(replies);
    }
    public String activeWorldJob() throws Exception { return message("-", "info", "world-info")[5]; }
    /** Recovery inspection only. Never resumes the game or performs a callback. */
    public AdminStatus inspectWorldJob(String job) throws Exception {
        return status(messageForJob(job, "world-wait", instance, job, "0"));
    }
    /** Call only after the operator has handled the terminal request and game state. */
    public void releaseHandledWorldJob(String job, String operation) throws Exception {
        // Check the immutable job binding before releasing the world's outstanding request.
        message(job, operation, "world-wait", instance, job, "0");
        if (!message(job, operation, "world-release", instance, job)[4].equals("released")) throw new IOException("missing release acknowledgment");
    }
    public AdminStatus scrubPublishedPacks(String job) throws Exception { return submitMaintenance(job, "scrub"); }
    public AdminStatus verifyDatabase(String job) throws Exception { return submitMaintenance(job, "verify"); }
    public AdminStatus deleteSnapshot(String job, long snapshotId) throws Exception {
        return submitMaintenance(job, "delete", Long.toString(snapshotId));
    }
    public AdminStatus restoreSnapshot(String job, long snapshotId, boolean durable) throws Exception {
        return submitMaintenance(job, durable ? "restore-durable" : "restore", Long.toString(snapshotId));
    }
    public AdminStatus rebuildIndex(String job) throws Exception { return submitMaintenance(job, "rebuild-index"); }
    public AdminStatus compactRepository(String job) throws Exception { return submitMaintenance(job, "compact"); }
    public AdminStatus repairMirror(String job) throws Exception { return submitMaintenance(job, "repair-mirror"); }
    /** Historical diagnostic only; never a grant to resume writes or restart. */
    public String jobWarning(String job) throws Exception {
        String[] m = message(job, "warning", "world-warning", instance, job);
        if (!m[4].equals("info")) throw new IOException("invalid job warning");
        return m[5];
    }
    private static long positive(String s) throws IOException {
        try { long n = Long.parseLong(s); if (n > 0 && Long.toString(n).equals(s)) return n; }
        catch (NumberFormatException ignored) { }
        throw new IOException("invalid snapshot number");
    }
    /** Null means still pending. Retry transport failures on this same object with the SAME ID. */
    public Completion step(int waitMillis) throws Exception {
        if (waitMillis < 0 || waitMillis > 30000) throw new IllegalArgumentException("waitMillis must be 0..30000");
        if (phase == Phase.SUBMIT) submit();
        if (phase == Phase.WAIT) {
            String[] m = message(id, op, "world-wait", instance, id, Integer.toString(waitMillis));
            if (m[4].equals("queued") || m[4].equals("waiting") || m[4].equals("running")) return null;
            if (!m[4].equals("done")) {
                phase = Phase.HALTED;
                throw new IllegalStateException("world held: " + id + " " + m[4] + " " + m[5]);
            }
            if (target == 0) receipt = new Completion(positive(m[5]), 0);
            else {
                String prefix = "target=" + target + " protection=";
                if (!m[5].startsWith(prefix)) throw new IOException("rollback target mismatch");
                long protection = positive(m[5].substring(prefix.length()));
                if (protection <= target) throw new IOException("invalid protection snapshot");
                receipt = new Completion(target, protection);
            }
            phase = Phase.HALTED;
            if (target == 0) world.saveOn(); else world.startServer();
            phase = Phase.RELEASE; // Lost RELEASE reply must never repeat save-on or start another JVM.
        }
        if (phase != Phase.RELEASE) throw new IllegalStateException("no retryable request");
        if (!message(id, op, "world-release", instance, id)[4].equals("released")) throw new IOException("missing release acknowledgment");
        phase = Phase.IDLE;
        return receipt;
    }
}
