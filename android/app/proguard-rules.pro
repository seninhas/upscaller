-dontwarn okhttp3.**
-dontwarn okio.**

# Flatten obfuscated internal packages to shrink DEX string/type tables cleanly
-repackageclasses 'o'

# Strip verbose debug/info library logs in release builds
-assumenosideeffects class android.util.Log {
    public static int v(...);
    public static int d(...);
    public static int i(...);
}

# Preserve reflective 3-arg checkServerTrusted required by Android X509TrustManagerExtensions
-keepclassmembers class com.upscaler.companion.data.PinnedSpkiTrustManager {
    public java.util.List checkServerTrusted(java.security.cert.X509Certificate[], java.lang.String, java.lang.String);
}
-keepclassmembers class com.upscaler.companion.data.SpkiCaptureTrustManager {
    public java.util.List checkServerTrusted(java.security.cert.X509Certificate[], java.lang.String, java.lang.String);
}
