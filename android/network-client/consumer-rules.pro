# The apps' shell libraries call these by name (ratspeak-shell).
-keep class org.ratspeak.android.RatspeakHostClient { *; }
# The host finds this by name (ratspeak-vault).
-keep class org.ratspeak.core.client.RatspeakProfileSecrets { *; }
# ratspeak-shell finds these by name.
-keep class org.ratspeak.core.client.RatspeakBiometry { *; }
-keep class org.ratspeak.core.client.RatspeakAgreement { *; }
