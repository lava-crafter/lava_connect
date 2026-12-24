// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.nativecore;

/** Host JVM smoke test of the exact JNI names and handle contract (not Android APIs). */
public final class NativeCore {
    private static native String greeting();
    private static native long create(String dir, String name, String key, int port, int wifiDirect, boolean dataSync);
    private static native void stop(long handle);
    private static native void command(long handle, String json);
    private static native String snapshot(long handle);
    private static native String events(long handle);
    private static native int syncOpen(long handle, String deviceId);
    private static native int syncTake(long handle, String channelId);

    private static void expectIllegalState(Runnable operation) {
        try {
            operation.run();
            throw new AssertionError("missing JNI IllegalStateException");
        } catch (IllegalStateException expected) { /* required JNI exception */ }
    }

    private static String find(String text, String pattern) {
        var matcher = java.util.regex.Pattern.compile(pattern).matcher(text);
        return matcher.find() ? matcher.group(1) : null;
    }

    private static <T> T await(String what, java.util.function.Supplier<T> check) throws InterruptedException {
        long deadline = System.nanoTime() + 15_000_000_000L;
        while (System.nanoTime() < deadline) {
            T found = check.get();
            if (found != null) return found;
            Thread.sleep(20);
        }
        throw new AssertionError("timed out: " + what);
    }

    private static java.io.FileDescriptor descriptor(int fd) throws ReflectiveOperationException {
        var result = new java.io.FileDescriptor();
        var field = java.io.FileDescriptor.class.getDeclaredField("fd");
        field.setAccessible(true);
        field.setInt(result, fd);
        return result;
    }

    /** Two cores in this process pair, allow data sync, and pass bytes through real descriptors. */
    private static void syncRoundTrip(String directory) throws Exception {
        long a = create(directory + "-a", "A", "ab".repeat(32), 0, 0, true);
        long b = create(directory + "-b", "B", "ab".repeat(32), 0, 0, true);
        String idA = find(snapshot(a), "\"device_id\":\"([0-9a-f]{64})\"");
        String idB = find(snapshot(b), "\"device_id\":\"([0-9a-f]{64})\"");
        if (syncOpen(a, idB) != -1) throw new AssertionError("opened a channel to an unknown device");
        if (syncTake(a, "no such channel") != -1) throw new AssertionError("took an unknown channel");
        String port = find(snapshot(b), "\"listen_port\":([0-9]+)");
        command(a, "{\"type\":\"add_address\",\"address\":\"127.0.0.1:" + port + "\"}");
        String code = "\"pairing_code\":\"([^\"]+)\"";
        String codeA = await("code on A", () -> find(snapshot(a), code));
        String codeB = await("code on B", () -> find(snapshot(b), code));
        command(a, "{\"type\":\"confirm_pair\",\"device_id\":\"" + idB + "\",\"pairing_code\":\"" + codeA + "\"}");
        command(b, "{\"type\":\"confirm_pair\",\"device_id\":\"" + idA + "\",\"pairing_code\":\"" + codeB + "\"}");
        for (long core : new long[] {a, b}) {
            await("connected", () -> find(snapshot(core), "\"state\":\"(connected)\""));
            command(core, "{\"type\":\"set_capability\",\"device_id\":\"" + (core == a ? idB : idA) + "\",\"capability\":8,\"enabled\":true}");
        }
        for (long core : new long[] {a, b}) await("ready", () -> find(snapshot(core), "\"data_sync_ready\":(true)"));

        int near = syncOpen(a, idB);
        if (near < 0) throw new AssertionError("no channel");
        String channel = await("sync_incoming", () -> find(events(b), "\"type\":\"sync_incoming\",[^}]*\"channel_id\":\"([^\"]+)\""));
        int far = syncTake(b, channel);
        if (far < 0 || syncTake(b, channel) != -1) throw new AssertionError("a channel is taken once");
        try (var out = new java.io.FileOutputStream(descriptor(near)); var in = new java.io.FileInputStream(descriptor(far))) {
            out.write("hello".getBytes());
            // Not readNBytes: it asks for the position, which a socket does not have.
            for (byte expected : "hello".getBytes()) if (in.read() != expected) throw new AssertionError("wrong bytes");
            out.close();
            if (in.read() != -1) throw new AssertionError("no end of stream");
        }
        await("sync_ended", () -> find(events(b), "\"type\":\"sync_ended\",\"channel_id\":\"(" + channel + ")\""));
        stop(a);
        stop(b);
    }

    public static void main(String[] args) throws Exception {
        System.load(args[0]);
        if (!greeting().equals("Hello from Lava Connect Core")) throw new AssertionError("JNI greeting");
        expectIllegalState(() -> create(null, "JNI smoke", "ab".repeat(32), 0, 0, true));
        expectIllegalState(() -> create(args[1], "JNI smoke", "ab".repeat(32), 70000, 0, true));
        long handle = create(args[1], "JNI smoke \u0000 🚀 汉字", "ab".repeat(32), 0, 0, true);
        if (handle <= 0) throw new AssertionError("invalid handle");
        String snapshot = snapshot(handle);
        var matcher = java.util.regex.Pattern.compile("\"device_id\":\"([0-9a-f]{64})\"").matcher(snapshot);
        if (!matcher.find()) throw new AssertionError("missing identity");
        String id = matcher.group(1);
        if (!snapshot.contains("\"running\":true")) throw new AssertionError("core not running");
        if (!snapshot.matches("(?s).*\"listen_port\":[1-9][0-9]*.*")) throw new AssertionError("listen port missing");
        if (!snapshot.contains("\\u0000") || !snapshot.contains("🚀 汉字")) throw new AssertionError("JNI Unicode conversion");
        final long activeHandle = handle;
        expectIllegalState(() -> command(activeHandle, null));
        expectIllegalState(() -> command(activeHandle, "not JSON"));
        expectIllegalState(() -> command(activeHandle, "{\"type\":\"send_clipboard\",\"mime_type\":\"text/plain\",\"data\":\"!\"}"));
        command(handle, "{\"type\":\"add_address\",\"address\":\"127.0.0.1:9\"}");
        command(handle, "{\"type\":\"mark_clipboard_applied\",\"content_hash\":\"" + "00".repeat(32) + "\"}");
        if (!events(handle).startsWith("[")) throw new AssertionError("event contract");
        stop(handle);
        try {
            snapshot(handle);
            throw new AssertionError("stopped handle accepted");
        } catch (IllegalStateException expected) { /* required JNI exception */ }
        handle = create(args[1], "JNI smoke restarted", "ab".repeat(32), 0, 0, true);
        if (!snapshot(handle).contains("\"device_id\":\"" + id + "\"")) throw new AssertionError("identity changed");
        stop(handle);
        syncRoundTrip(args[1]);
        System.out.println("JNI host smoke passed");
    }
}
