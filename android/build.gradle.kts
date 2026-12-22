buildscript {
    repositories {
        google()
        mavenCentral()
    }
    dependencies {
        classpath("com.android.tools.build:gradle:8.11.2")
        classpath("org.jetbrains.kotlin:kotlin-gradle-plugin:1.9.25")
    }
}

allprojects {
    repositories {
        google()
        mavenCentral()
    }
}

// Tauri's library lives in Cargo's registry and `:network-client` is also
// built by Ratspeak's project: their outputs stay in this build's folder.
subprojects {
    if (path == ":tauri-android" || path == ":network-client") {
        layout.buildDirectory.set(rootProject.layout.buildDirectory.dir("modules/$name"))
    }
}
