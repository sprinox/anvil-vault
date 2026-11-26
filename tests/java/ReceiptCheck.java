import java.io.IOException;
import java.util.ArrayList;
import java.util.List;

/** Lost replies are ambiguous: the local lifecycle action is never repeated by step(). */
public final class ReceiptCheck implements VaultPeer.World {
    static final String INST = "a".repeat(32);
    final List<String> events = new ArrayList<>();
    String state = "queued", field = "", replyId = "job", replyOp = "backup";
    boolean dropSubmit = true, dropRelease = true, failFlush;
    public void saveOff() { events.add("off"); }
    public void saveAllFlushAndWait() throws IOException {
        events.add("flush"); if (failFlush) throw new IOException("save failed");
    }
    public void saveOn() { events.add("on"); }
    public Process serverProcess() { throw new AssertionError(); }
    public void requestStop() { throw new AssertionError(); }
    public void startServer() { throw new AssertionError(); }
    String call(String... args) throws IOException {
        String prefix = "AVP2\t" + INST + "\t";
        return switch (args[0]) {
            case "world-info" -> prefix + "-\tinfo\tinfo\t-\n";
            case "world-submit" -> {
                events.add("submit");
                if (dropSubmit) { dropSubmit = false; throw new IOException("lost submit reply"); }
                yield prefix + "job\tbackup\tqueued\t\n";
            }
            case "world-wait" -> prefix + replyId + "\t" + replyOp + "\t" + state + "\t" + field + "\n";
            case "world-release" -> {
                events.add("release");
                if (dropRelease) { dropRelease = false; throw new IOException("lost release reply"); }
                yield prefix + "job\tbackup\treleased\t1\n";
            }
            default -> throw new AssertionError();
        };
    }
    interface Action { void run() throws Exception; }
    static void rejected(Action a) throws Exception {
        try { a.run(); } catch (IOException | IllegalStateException expected) { return; }
        throw new AssertionError("unexpected permission");
    }
    static void check(boolean ok) { if (!ok) throw new AssertionError(); }
    public static void main(String[] args) throws Exception {
        var w = new ReceiptCheck(); var p = new VaultPeer(INST, w, w::call);
        rejected(() -> p.backup("job", "backup"));
        check(w.events.equals(List.of("off", "flush", "submit")));
        check(p.step(0) == null);
        w.state = "waiting"; check(p.step(0) == null);
        w.state = "done"; w.field = "1"; w.replyId = "different-job";
        rejected(() -> p.step(0));
        w.replyId = "job"; w.replyOp = "rollback 1"; rejected(() -> p.step(0));
        w.replyOp = "backup"; w.field = ""; rejected(() -> p.step(0));
        check(!w.events.contains("on"));
        w.field = "1"; rejected(() -> p.step(0));
        check(p.step(0).snapshot() == 1);
        check(w.events.equals(List.of("off", "flush", "submit", "submit", "on", "release", "release")));
        var recovery = new ReceiptCheck(); recovery.state = "failed";
        var operator = new VaultPeer(INST, recovery, recovery::call);
        rejected(() -> operator.releaseHandledWorldJob("job", "rollback 1"));
        check(recovery.events.isEmpty());
        var broken = new ReceiptCheck(); broken.failFlush = true;
        var held = new VaultPeer(INST, broken, broken::call);
        rejected(() -> held.backup("job", "backup")); rejected(() -> held.step(0));
        check(broken.events.equals(List.of("off", "flush")));
    }
}
