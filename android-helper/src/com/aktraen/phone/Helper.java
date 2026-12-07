package com.aktraen.phone;

import android.content.ClipData;
import android.os.Binder;
import android.os.Build;
import android.os.IBinder;
import android.os.Parcel;
import android.os.SystemClock;
import android.net.LocalSocket;
import android.net.LocalSocketAddress;
import android.view.InputDevice;
import android.view.InputEvent;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;

import org.json.JSONObject;

import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;

/**
 * The phone daemon's framework side, run as the shell user with app_process: clipboard get/set and change
 * events, text input, rotation events. Talks to the daemon over the abstract unix socket {@code @aktraen-phone}
 * with newline-delimited JSON (see the daemon's {@code helper.rs}). One code path per API level: 30 and 33.
 */
public final class Helper {
    static final String SOCKET = "aktraen-phone";
    static final String PACKAGE = "com.android.shell";
    static final int USER = 0;
    static final int KEYCODE_PASTE = 279;
    static final int INJECT_WAIT_FOR_FINISH = 2;

    static final int SDK = Build.VERSION.SDK_INT;
    static final Object WRITE_LOCK = new Object();

    static Object clipboard;
    static Object inputManager;
    static Method injectInputEvent;
    static volatile OutputStream out;
    static volatile String lastClip;
    static volatile int rotation;

    private Helper() {
    }

    static void log(String message) {
        android.util.Log.i("aktraen-phone-helper", message);
    }

    static IBinder waitForService(String name) throws Exception {
        Class<?> sm = Class.forName("android.os.ServiceManager");
        Method get = sm.getMethod("getService", String.class);
        while (true) {
            IBinder binder = (IBinder) get.invoke(null, name);
            if (binder != null) {
                return binder;
            }
            Thread.sleep(500);
        }
    }

    static Object asInterface(String iface, IBinder binder) throws Exception {
        return Class.forName(iface + "$Stub").getMethod("asInterface", IBinder.class).invoke(null, binder);
    }

    static Method method(Object target, String name, int params) {
        for (Method m : target.getClass().getMethods()) {
            if (m.getName().equals(name) && m.getParameterTypes().length == params) {
                return m;
            }
        }
        throw new IllegalStateException("no " + name + "/" + params + " on API " + SDK);
    }

    // --- Clipboard ---

    static void setClip(String text) throws Exception {
        ClipData data = ClipData.newPlainText("aktraen", text);
        if (SDK >= 33) {
            method(clipboard, "setPrimaryClip", 4).invoke(clipboard, data, PACKAGE, null, USER);
        } else {
            method(clipboard, "setPrimaryClip", 3).invoke(clipboard, data, PACKAGE, USER);
        }
    }

    static String getClip() throws Exception {
        ClipData data;
        if (SDK >= 33) {
            data = (ClipData) method(clipboard, "getPrimaryClip", 3).invoke(clipboard, PACKAGE, null, USER);
        } else {
            data = (ClipData) method(clipboard, "getPrimaryClip", 2).invoke(clipboard, PACKAGE, USER);
        }
        if (data == null || data.getItemCount() == 0) {
            return null;
        }
        ClipData.Item item = data.getItemAt(0);
        if (item.getText() != null) {
            return item.getText().toString();
        }
        if (item.getUri() != null) {
            return item.getUri().toString();
        }
        return null;
    }

    static void clipChanged() {
        try {
            String text = getClip();
            if (text != null && !text.equals(lastClip)) {
                lastClip = text;
                JSONObject message = new JSONObject();
                message.put("t", "clipboard");
                message.put("text", text);
                send(message);
            }
        } catch (Exception e) {
            log("clipboard read: " + e);
        }
    }

    static void listenClipboard() {
        Binder listener = new Binder() {
            @Override
            protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) {
                if (code == IBinder.FIRST_CALL_TRANSACTION) {
                    data.enforceInterface("android.content.IOnPrimaryClipChangedListener");
                    clipChanged();
                    return true;
                }
                try {
                    return super.onTransact(code, data, reply, flags);
                } catch (Exception e) {
                    return false;
                }
            }
        };
        listener.attachInterface(null, "android.content.IOnPrimaryClipChangedListener");
        try {
            Object proxy = asInterface("android.content.IOnPrimaryClipChangedListener", listener);
            if (SDK >= 33) {
                method(clipboard, "addPrimaryClipChangedListener", 4).invoke(clipboard, proxy, PACKAGE, null, USER);
            } else {
                method(clipboard, "addPrimaryClipChangedListener", 3).invoke(clipboard, proxy, PACKAGE, USER);
            }
        } catch (Exception e) {
            log("clipboard listener: " + e);
        }
        Thread poll = new Thread(() -> {
            while (true) {
                clipChanged();
                SystemClock.sleep(1000);
            }
        }, "clipboard-poll");
        poll.setDaemon(true);
        poll.start();
    }

    // --- Text ---

    static boolean typeable(String text) {
        for (int i = 0; i < text.length(); i++) {
            char c = text.charAt(i);
            if (!(c == '\n' || c == '\t' || (c >= 0x20 && c < 0x7f))) {
                return false;
            }
        }
        return true;
    }

    static void inject(InputEvent event) throws Exception {
        injectInputEvent.invoke(inputManager, event, INJECT_WAIT_FOR_FINISH);
    }

    static void key(int action, int keyCode) throws Exception {
        long now = SystemClock.uptimeMillis();
        inject(new KeyEvent(now, now, action, keyCode, 0, 0, KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0,
                InputDevice.SOURCE_KEYBOARD));
    }

    /** ASCII as key events; anything else through the clipboard and KEYCODE_PASTE. */
    static void type(String text) throws Exception {
        if (text.isEmpty()) {
            return;
        }
        if (typeable(text)) {
            KeyEvent[] events = KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD).getEvents(text.toCharArray());
            if (events != null) {
                for (KeyEvent event : events) {
                    event.setSource(InputDevice.SOURCE_KEYBOARD);
                    inject(event);
                }
                return;
            }
        }
        lastClip = text;
        setClip(text);
        SystemClock.sleep(50);
        key(KeyEvent.ACTION_DOWN, KEYCODE_PASTE);
        key(KeyEvent.ACTION_UP, KEYCODE_PASTE);
    }

    // --- Rotation ---

    static int watchRotation() throws Exception {
        Object wm = asInterface("android.view.IWindowManager", waitForService("window"));
        Binder watcher = new Binder() {
            @Override
            protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) {
                if (code == IBinder.FIRST_CALL_TRANSACTION) {
                    data.enforceInterface("android.view.IRotationWatcher");
                    rotation = data.readInt();
                    try {
                        JSONObject message = new JSONObject();
                        message.put("t", "rotation");
                        message.put("rotation", rotation);
                        send(message);
                    } catch (Exception e) {
                        log("rotation: " + e);
                    }
                    return true;
                }
                try {
                    return super.onTransact(code, data, reply, flags);
                } catch (Exception e) {
                    return false;
                }
            }
        };
        watcher.attachInterface(null, "android.view.IRotationWatcher");
        Object proxy = asInterface("android.view.IRotationWatcher", watcher);
        Method watch = method(wm, "watchRotation", 2);
        return (Integer) watch.invoke(wm, proxy, 0);
    }

    // --- Daemon link ---

    static void send(JSONObject message) {
        OutputStream stream = out;
        if (stream == null) {
            return;
        }
        byte[] line = (message.toString() + "\n").getBytes(StandardCharsets.UTF_8);
        synchronized (WRITE_LOCK) {
            try {
                stream.write(line);
                stream.flush();
            } catch (Exception e) {
                log("send: " + e);
            }
        }
    }

    static void handle(JSONObject message) throws Exception {
        String type = message.optString("t");
        if ("ping".equals(type)) {
            JSONObject pong = new JSONObject();
            pong.put("t", "pong");
            pong.put("id", message.getLong("id"));
            send(pong);
        } else if ("clipboard_set".equals(type)) {
            String text = message.getString("text");
            lastClip = text;
            setClip(text);
        } else if ("text".equals(type)) {
            type(message.getString("text"));
        } else {
            log("unknown message " + type);
        }
    }

    static void session() throws Exception {
        LocalSocket socket = new LocalSocket(LocalSocket.SOCKET_STREAM);
        try {
            socket.connect(new LocalSocketAddress(SOCKET, LocalSocketAddress.Namespace.ABSTRACT));
            out = socket.getOutputStream();
            JSONObject hello = new JSONObject();
            hello.put("t", "hello");
            hello.put("sdk", SDK);
            hello.put("rotation", rotation);
            send(hello);
            log("connected, API " + SDK);
            String last = lastClip;
            if (last != null) {
                JSONObject clip = new JSONObject();
                clip.put("t", "clipboard");
                clip.put("text", last);
                send(clip);
            }
            BufferedReader in = new BufferedReader(new InputStreamReader(socket.getInputStream(),
                    StandardCharsets.UTF_8));
            String line;
            while ((line = in.readLine()) != null) {
                try {
                    handle(new JSONObject(line));
                } catch (Exception e) {
                    log("message: " + e);
                }
            }
        } finally {
            out = null;
            socket.close();
        }
    }

    public static void main(String[] args) throws Exception {
        if (SDK != 30 && SDK != 33) {
            log("untested API level " + SDK + ", using the " + (SDK >= 33 ? "33" : "30") + " path");
        }
        clipboard = asInterface("android.content.IClipboard", waitForService("clipboard"));
        waitForService("input");
        Class<?> imClass = Class.forName("android.hardware.input.InputManager");
        inputManager = imClass.getMethod("getInstance").invoke(null);
        injectInputEvent = imClass.getMethod("injectInputEvent", InputEvent.class, int.class);
        rotation = watchRotation();
        try {
            lastClip = getClip();
        } catch (Exception e) {
            log("clipboard: " + e);
        }
        listenClipboard();
        while (true) {
            try {
                session();
            } catch (Exception e) {
                log("daemon link: " + e);
            }
            SystemClock.sleep(1000);
        }
    }
}
