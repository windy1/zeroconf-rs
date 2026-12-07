package org.zeroconf.android;

import android.content.Context;
import android.net.nsd.NsdManager;
import android.net.nsd.NsdServiceInfo;
import org.json.JSONObject;
import java.net.InetAddress;
import java.nio.charset.StandardCharsets;
import java.util.ArrayDeque;
import java.util.HashSet;
import java.util.Set;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.TimeUnit;

/** JNI adapter owned by zeroconf's AndroidEventLoop. Requires API 21+. */
public final class NsdBridge implements AutoCloseable {
    public static native void initialize(Context applicationContext);
    private final NsdManager manager;
    private final ArrayBlockingQueue<String> events = new ArrayBlockingQueue<>(256);
    private final ArrayDeque<NsdServiceInfo> pending = new ArrayDeque<>();
    private final Set<String> present = new HashSet<>();
    private NsdManager.DiscoveryListener discovery;
    private NsdManager.RegistrationListener registration;
    private boolean closed, resolving;
    private NsdBridge(Context context) {
        manager = (NsdManager) context.getApplicationContext().getSystemService(Context.NSD_SERVICE);
        if (manager == null) throw new IllegalStateException("NSD service unavailable");
    }
    private synchronized void emit(JSONObject event) {
        if (!closed && !events.offer(event.toString())) {
            // A stalled consumer must see the failure rather than silently lose removals.
            events.clear();
            events.offer("{\"error\":\"Android NSD event queue overflow; restart discovery\"}");
        }
    }
    private void failure(String operation, int code) {
        try { emit(new JSONObject().put("error", operation + ": " + code)); }
        catch (org.json.JSONException impossible) { throw new AssertionError(impossible); }
    }
    public String poll(long timeoutMillis) throws InterruptedException {
        return events.poll(timeoutMillis, TimeUnit.MILLISECONDS);
    }
    public static NsdBridge start(Context context, String json) throws Exception {
        NsdBridge bridge = new NsdBridge(context);
        JSONObject spec = new JSONObject(json);
        try {
            if (spec.isNull("name")) bridge.browse(spec.getString("kind"));
            else bridge.register(spec);
            return bridge;
        } catch (Exception e) { bridge.close(); throw e; }
    }
    private void register(JSONObject spec) throws Exception {
        NsdServiceInfo info = new NsdServiceInfo();
        info.setServiceName(spec.getString("name"));
        info.setServiceType(spec.getString("kind"));
        info.setPort(spec.getInt("port"));
        JSONObject txt = spec.optJSONObject("txt");
        if (txt != null) {
            java.util.Iterator<String> keys = txt.keys();
            while (keys.hasNext()) { String key=keys.next(); info.setAttribute(key, txt.getString(key)); }
        }
        registration = new NsdManager.RegistrationListener() {
            public void onServiceRegistered(NsdServiceInfo actual) {
                try { emit(new JSONObject().put("event", "registered").put("name", actual.getServiceName())); }
                catch (Exception e) { failure(e.toString(), -1); }
            }
            public void onRegistrationFailed(NsdServiceInfo info, int error) { failure("register", error); }
            public void onServiceUnregistered(NsdServiceInfo info) {}
            public void onUnregistrationFailed(NsdServiceInfo info, int error) { failure("unregister", error); }
        };
        manager.registerService(info, NsdManager.PROTOCOL_DNS_SD, registration);
    }
    private void browse(String kind) {
        discovery = new NsdManager.DiscoveryListener() {
            public void onDiscoveryStarted(String type) {}
            public void onDiscoveryStopped(String type) {}
            public void onStartDiscoveryFailed(String type,int error) { failure("start discovery",error); }
            public void onStopDiscoveryFailed(String type,int error) { failure("stop discovery",error); }
            public void onServiceFound(NsdServiceInfo info) {
                synchronized (NsdBridge.this) {
                    if (closed || present.size() >= 256 || !present.add(info.getServiceName())) return;
                    pending.addLast(info); resolveNext();
                }
            }
            public void onServiceLost(NsdServiceInfo info) {
                synchronized (NsdBridge.this) {
                    present.remove(info.getServiceName());
                    java.util.Iterator<NsdServiceInfo> iterator = pending.iterator();
                    while (iterator.hasNext()) {
                        if (iterator.next().getServiceName().equals(info.getServiceName())) iterator.remove();
                    }
                    try { emit(new JSONObject().put("event","remove").put("name",info.getServiceName())); }
                    catch (Exception e) { failure(e.toString(),-1); }
                }
            }
        };
        manager.discoverServices(kind, NsdManager.PROTOCOL_DNS_SD, discovery);
    }
    @SuppressWarnings("deprecation")
    private synchronized void resolveNext() {
        if (closed || resolving || pending.isEmpty()) return;
        NsdServiceInfo info = pending.removeFirst();
        resolving = true;
        try { manager.resolveService(info, new NsdManager.ResolveListener() {
            public void onResolveFailed(NsdServiceInfo info,int error) {
                synchronized (NsdBridge.this) {
                    resolving=false; present.remove(info.getServiceName());
                    failure("resolve "+info.getServiceName(),error); resolveNext();
                }
            }
            public void onServiceResolved(NsdServiceInfo result) {
                synchronized (NsdBridge.this) {
                    resolving=false;
                    if (!closed && present.contains(result.getServiceName())) {
                        try {
                            InetAddress host=result.getHost();
                            if (host == null) throw new IllegalStateException("No resolved address");
                            JSONObject txt=new JSONObject();
                            for (java.util.Map.Entry<String,byte[]> entry:result.getAttributes().entrySet())
                                txt.put(entry.getKey(),entry.getValue()==null ? "" : new String(entry.getValue(),StandardCharsets.UTF_8));
                            emit(new JSONObject().put("event","add").put("name",result.getServiceName())
                                .put("address",host.getHostAddress()).put("host",host.getHostAddress())
                                .put("port",result.getPort()).put("txt",txt));
                        } catch (Exception e) { failure(e.toString(),-1); }
                    }
                    resolveNext();
                }
            }
        }); } catch (RuntimeException e) { resolving=false; failure(e.toString(),-1); resolveNext(); }
    }
    @Override public synchronized void close() {
        if (closed) return;
        closed=true;
        pending.clear(); present.clear(); events.clear();
        if (discovery!=null) { try { manager.stopServiceDiscovery(discovery); } catch (RuntimeException ignored) {} discovery=null; }
        if (registration!=null) { try { manager.unregisterService(registration); } catch (RuntimeException ignored) {} registration=null; }
        // An in-flight legacy resolver cannot be cancelled; closed suppresses its result.
    }
}
