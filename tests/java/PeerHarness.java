import java.io.*;
import java.nio.charset.StandardCharsets;
import java.nio.file.*;

/** Independent launcher JVM and disposable server JVM. Only the server opens level.dat. */
public final class PeerHarness implements VaultPeer.World {
    // Exceeds a typical Windows pipe buffer after protocol encoding.
    static final String NOTE = "\u5b9a\u65f6\t%0A\r\n" + "X".repeat(4000);
    private final Path save;
    private Process server;
    private BufferedWriter commands;
    private BufferedReader replies;
    PeerHarness(Path save) { this.save = save; }
    private static void game(Path save) throws Exception {
        String data = Files.readString(save), state = "writing";
        System.out.println("ready");
        for (var in = new BufferedReader(new InputStreamReader(System.in));;) {
            String line = in.readLine();
            if (line == null) return;
            if (line.equals("stop")) { Files.writeString(save, data); return; }
            if (line.startsWith("dirty ") && state.equals("writing")) data = line.substring(6);
            if (line.equals("off")) state = "paused";
            if (line.equals("flush")) Files.writeString(save, data);
            if (line.equals("on")) state = "writing";
            System.out.println(state + ":" + data);
        }
    }
    public void startServer() throws Exception {
        if (server != null && server.isAlive()) throw new AssertionError("duplicate server start");
        server = new ProcessBuilder("java", "-cp", System.getProperty("java.class.path"), "PeerHarness", "game", save.toString())
                .redirectError(ProcessBuilder.Redirect.INHERIT).start();
        commands = server.outputWriter(StandardCharsets.UTF_8);
        replies = server.inputReader(StandardCharsets.UTF_8);
        if (!"ready".equals(replies.readLine())) throw new IOException("game startup failed");
    }
    private String gameCommand(String cmd) throws Exception {
        commands.write(cmd); commands.newLine(); commands.flush();
        var reply = replies.readLine();
        if (reply == null) throw new EOFException();
        return reply;
    }
    public void saveOff() throws Exception { gameCommand("off"); }
    public void saveAllFlushAndWait() throws Exception { gameCommand("flush"); }
    public void saveOn() throws Exception { gameCommand("on"); }
    public Process serverProcess() { return server; }
    public void requestStop() throws Exception { commands.write("stop\n"); commands.flush(); }
    public static void main(String[] args) throws Exception {
        if (args[0].equals("game")) { game(Path.of(args[1])); return; }
        var world = new PeerHarness(Path.of(args[2]).resolve("level.dat"));
        var peer = new VaultPeer(Path.of(args[0]), Path.of(args[1]), args[3], world);
        var input = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
        world.startServer();
        try {
            for (String line; (line = input.readLine()) != null;) {
                String[] f = line.split(" ");
                switch (f[0]) {
                    case "offline-poll" -> {
                        try { peer.step(0); throw new AssertionError("offline wait succeeded"); }
                        catch (IOException expected) { System.out.println("disconnected"); continue; }
                    }
                    case "backup" -> peer.backup(f[1], f[2]);
                    case "annotated" -> peer.backup(f[1], "backup", VaultPeer.BackupKind.AUTOMATIC, NOTE);
                    case "metadata-check" -> {
                        long cursor = 0;
                        boolean found = false;
                        do {
                            var page = peer.listSnapshots(cursor, 2);
                            for (var row : page.snapshots()) {
                                if (row.id() == Long.parseLong(f[1])) {
                                    if (!row.equals(peer.getSnapshot(row.id())) || !row.kind().equals("automatic")
                                            || !row.note().equals(NOTE) || row.created() <= 0) throw new AssertionError(row);
                                    found = true;
                                }
                            }
                            cursor = page.nextCursor();
                        } while (cursor != -1);
                        if (!found || !peer.health().state().equals("online")) throw new AssertionError();
                        var audit = peer.verifyDatabase("java-verify");
                        var followUp = peer.submitAfter("java-watch", audit.id(), "watch");
                        audit = peer.stepMaintenance(audit.id(), 30000);
                        if (!audit.state().equals("done") || !audit.result().matches("snapshots=[0-9]+ objects=[0-9]+")) throw new AssertionError(audit);
                        if (!peer.stepMaintenance(followUp.id(), 30000).state().equals("done") || peer.jobs().isEmpty()) throw new AssertionError();
                        var scrub = peer.scrubPublishedPacks("java-scrub");
                        scrub = peer.stepMaintenance(scrub.id(), 30000);
                        if (!scrub.state().equals("done") || !scrub.result().matches("packs=[1-9][0-9]* physical_frames=[1-9][0-9]*")) throw new AssertionError(scrub);
                        System.out.println("metadata-ok");
                        continue;
                    }
                    case "blocked-rollback" -> {
                        try { peer.rollback(f[1], Long.parseLong(f[2])); throw new AssertionError("rollback accepted"); }
                        catch (IOException e) { if (!e.getMessage().contains("--no-rollback")) throw e; }
                    }
                    case "rollback" -> peer.rollback(f[1], Long.parseLong(f[2]));
                    case "poll" -> {
                        var r = peer.step(Integer.parseInt(f[1]));
                        System.out.println(r == null ? "pending" : "done " + r.snapshot() + " " + r.protection());
                        continue;
                    }
                    case "exit" -> { return; }
                    default -> { }
                }
                System.out.println(world.server.isAlive() ? world.gameCommand(f[0].equals("dirty") ? line : "state") : "stopped");
            }
        } finally {
            if (world.server.isAlive()) { world.requestStop(); world.server.waitFor(); }
        }
    }
}
