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
// - NEVER opens network sockets or stores input history.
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

    @Override
    public void onCreate() {
        super.onCreate();
        IntentFilter filter = new IntentFilter();
        filter.addAction(ACTION_COMMIT_B64);
        filter.addAction(ACTION_DELETE_BACKWARD);

        receiver = new BroadcastReceiver() {
            @Override
            public void onReceive(Context context, Intent intent) {
                if (intent == null || intent.getAction() == null) {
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
