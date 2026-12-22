# The apps' shell libraries call these by name (ratspeak-shell).
-keep class org.ratspeak.android.RatspeakHostClient { *; }
# The host finds this by name (ratspeak-vault).
-keep class org.ratspeak.core.client.RatspeakProfileSecrets { *; }
