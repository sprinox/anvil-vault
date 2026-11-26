import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Set;
import java.util.concurrent.TimeUnit;

/** Single logical world owner. Call from one manager thread outside the game tick loop. */
public final class VaultPeer {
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
    private String id, op;
    private long target;
    public record Completion(long snapshot, long protection) {}
    private Completion receipt;

    /** Pin the instance printed by ctl REPO world-info in the manager's configuration. */
    public VaultPeer(Path exe, Path repo, String instance, World world) {
        this(instance, world, args -> {
            var argv = new ArrayList<>(List.of(exe.toAbsolutePath().toString(), "ctl", repo.toAbsolutePath().toString()));
            argv.addAll(List.of(args));
            var p = new ProcessBuilder(argv).redirectError(ProcessBuilder.Redirect.INHERIT).start();
            try (var out = p.getInputStream()) {
                if (!p.waitFor(45, TimeUnit.SECONDS)) throw new IOException("ctl timeout");
                if (p.exitValue() != 0) throw new IOException("ctl rejected " + args[0]);
                return new String(out.readAllBytes(), StandardCharsets.UTF_8);
            } finally { if (p.isAlive()) p.destroyForcibly(); }
        });
    }
    VaultPeer(String instance, World world, Transport transport) {
        if (!instance.matches("[0-9a-f]{32}")) throw new IllegalArgumentException("invalid vault instance");
        this.instance = instance; this.world = world; this.transport = transport;
    }
    private String[] message(String job, String operation, String... args) throws Exception {
        String line = transport.call(args).replaceFirst("\\r?\\n\\z", "");
        String[] f = line.split("\t", -1);
        if (line.contains("\n") || line.contains("\r") || f.length != 6 || !f[0].equals("AVP2") || !f[1].equals(instance)
                || !f[2].equals(job) || !f[3].equals(operation)) throw new IOException("mismatched world receipt");
        return f;
    }
    private void begin(String job, String operation, long snapshot) throws Exception {
        if (phase != Phase.IDLE) throw new IllegalStateException("world request pending");
        if (!job.matches("[A-Za-z0-9_-]{1,64}") || job.equals("-")) throw new IllegalArgumentException("invalid request ID");
        String[] info = message("-", "info", "world-info");
        if (!info[4].equals("info") || !info[5].equals("-")) throw new IllegalStateException("recover previous world request first");
        id = job; op = operation; target = snapshot; receipt = null;
        phase = Phase.HALTED; // A partially executed lifecycle callback must not be replayed.
    }
    /** Use a new durable request ID (e.g. UUID) for each logical operation. */
    public void backup(String job, String mode) throws Exception {
        if (!BACKUPS.contains(mode)) throw new IllegalArgumentException("invalid backup mode");
        begin(job, mode, 0);
        world.saveOff(); world.saveAllFlushAndWait();
        phase = Phase.SUBMIT;
        submit();
    }
    /** Run in a launcher which survives stop; disable automatic server restarts first. */
    public void rollback(String job, long snapshot) throws Exception {
        if (snapshot <= 0) throw new IllegalArgumentException("invalid target");
        begin(job, "rollback " + snapshot, snapshot);
        Process server = world.serverProcess();
        if (server.isAlive()) world.requestStop();
        if (server.waitFor() != 0) throw new IOException("game JVM did not stop cleanly; rollback not submitted");
        phase = Phase.SUBMIT;
        submit();
    }
    private void submit() throws Exception {
        if (target == 0) message(id, op, "world-submit", instance, id, "saved", op);
        else message(id, op, "world-submit", instance, id, "stopped", "rollback", Long.toString(target));
        phase = Phase.WAIT;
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
            if (m[4].equals("queued") || m[4].equals("running")) return null;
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
