// SPDX-License-Identifier: MIT
// Copyright (c) 2026 MandroiPlayer contributors
//
// Minimal original Android InputMethodService that receives committed UTF-8 text (Base64)
// or explicit backward-delete commands from the managed MandroiPlayer host over ADB broadcast
// guarded by `android.permission.DUMP` (shell-only; regular apps cannot inject text).
//
// Privacy & security invariants:
// - NEVER logs user input text.
// - NEVER reads or writes the Android clipboard.
// - Uses a device-local Unix socket only, with no network listener or input history.
// - Commits text directly into the currently focused editable field via InputConnection.commitText.

package io.github.mandroiplayer.ime;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.inputmethodservice.InputMethodService;
import android.os.Build;
import android.util.Base64;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.EditorInfo;
import android.net.LocalServerSocket;
import android.net.LocalSocket;
import android.os.Handler;
import android.os.Looper;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.IOException;
import java.util.UUID;
import java.util.concurrent.FutureTask;
import java.util.concurrent.TimeUnit;

import java.nio.charset.StandardCharsets;

public final class MandroiImeService extends InputMethodService {
    public static final String ACTION_COMMIT_B64 =
            "io.github.mandroiplayer.ime.ACTION_COMMIT_B64";
    public static final String ACTION_DELETE_BACKWARD =
            "io.github.mandroiplayer.ime.ACTION_DELETE_BACKWARD";
    private static final String EXTRA_B64 = "b64";
    private static final String EXTRA_COUNT = "count";
    // Only ADB shell / privileged callers hold android.permission.DUMP.
    private static final String SENDER_PERMISSION = "android.permission.DUMP";

    private BroadcastReceiver receiver;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final String endpoint = "mandroi-" + UUID.randomUUID();
    private LocalServerSocket listener;
    private volatile boolean stopped;
    private long generation;
    private long sequence;
    private boolean editable;

    @Override public void onStartInput(EditorInfo info, boolean restarting) {
        super.onStartInput(info, restarting);
        generation++;
        sequence = 0;
        editable = info != null && info.inputType != 0;
    }

    @Override public void onFinishInput() {
        editable = false;
        generation++;
        super.onFinishInput();
    }

    // Read and write on a worker. Only the IME main looper may validate and mutate
    // InputConnection, so a focus transition cannot interleave the check and commit.
    private long dispatch(int op, long field, long id, byte[] bytes) {
        InputConnection ic = getCurrentInputConnection();
        if (stopped || !editable || !getCurrentInputStarted() || ic == null) return 0;
        if (op == 0) return generation;
        if (field != generation || id <= sequence) return 0;
        sequence = id;
        if (op == 1 && bytes.length > 0)
            return ic.commitText(new String(bytes, StandardCharsets.UTF_8), 1) ? generation : 0;
        if (op == 2 && bytes.length == 0)
            return ic.deleteSurroundingTextInCodePoints(1, 0) ? generation : 0;
        return 0;
    }

    private void serve(LocalServerSocket server) {
        while (!stopped) {
            try (LocalSocket socket = server.accept()) {
                int uid = socket.getPeerCredentials().getUid();
                if (uid != 2000 && uid != 0) continue;
                socket.setSoTimeout(2500);
                DataInputStream in = new DataInputStream(socket.getInputStream());
                DataOutputStream out = new DataOutputStream(socket.getOutputStream());
                while (!stopped) {
                    int op = in.readUnsignedByte();
                    long field = in.readLong(), id = in.readLong();
                    byte[] payload = new byte[in.readUnsignedShort()];
                    in.readFully(payload);
                    FutureTask<Long> request = new FutureTask<>(() -> dispatch(op, field, id, payload));
                    main.post(request);
                    try {
                        out.writeLong(request.get(1, TimeUnit.SECONDS));
                        out.flush();
                    } finally {
                        request.cancel(false);
                    }
                }
            } catch (Exception ignored) {
                // Disconnect or timeout. Never replay a command with an uncertain result.
            }
        }
    }

    @Override
    public void onCreate() {
        super.onCreate();
        try {
            LocalServerSocket server = new LocalServerSocket(endpoint);
            listener = server;
            new Thread(() -> serve(server), "mandroi-input").start();
        } catch (IOException ignored) {
            // Existing explicit bridge remains available if private transport is unavailable.
        }
        IntentFilter filter = new IntentFilter();
        filter.addAction("io.github.mandroiplayer.ime.SESSION");
        filter.addAction(ACTION_COMMIT_B64);
        filter.addAction(ACTION_DELETE_BACKWARD);

        receiver = new BroadcastReceiver() {
            @Override
            public void onReceive(Context context, Intent intent) {
                if (intent == null || intent.getAction() == null) {
                    return;
                }
                if ("io.github.mandroiplayer.ime.SESSION".equals(intent.getAction())) {
                    if (listener != null && isOrderedBroadcast()) setResultData(endpoint);
                    return;
                }
                InputConnection ic = getCurrentInputConnection();
                if (ic == null) {
                    return;
                }
                String action = intent.getAction();
                if (ACTION_COMMIT_B64.equals(action)) {
                    String b64 = intent.getStringExtra(EXTRA_B64);
                    if (b64 == null || b64.isEmpty()) {
                        return;
                    }
                    try {
                        byte[] raw = Base64.decode(b64, Base64.DEFAULT);
                        String text = new String(raw, StandardCharsets.UTF_8);
                        if (!text.isEmpty()) {
                            ic.commitText(text, 1);
                        }
                    } catch (IllegalArgumentException ignored) {
                        // Silently drop malformed payloads; never log input text.
                    }
                } else if (ACTION_DELETE_BACKWARD.equals(action)) {
                    int count = intent.getIntExtra(EXTRA_COUNT, 1);
                    if (count > 0 && count <= 64) {
                        ic.deleteSurroundingText(count, 0);
                    }
                }
            }
        };

        if (Build.VERSION.SDK_INT >= 33) {
            registerReceiver(receiver, filter, SENDER_PERMISSION, null, Context.RECEIVER_EXPORTED);
        } else {
            registerReceiver(receiver, filter, SENDER_PERMISSION, null);
        }
    }

    @Override
    public void onDestroy() {
        stopped = true;
        if (listener != null) {
            try { listener.close(); } catch (IOException ignored) {}
        }
        if (receiver != null) {
            try {
                unregisterReceiver(receiver);
            } catch (IllegalArgumentException ignored) {
                // Already unregistered.
            }
            receiver = null;
        }
        super.onDestroy();
    }

    @Override
    public boolean onEvaluateInputViewShown() {
        // Keep desktop/tablet viewport clean without popping up an on-screen software keyboard.
        return false;
    }
}
