import java.util.Properties

// Ratspeak Core for Android (`org.ratspeak.core`): the network service,
// its window and the client other apps use, from this repo's modules. The
// native libraries come from build-android-libs.sh.
plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

val networkVersion = rootProject.file("../VERSION").readText().trim()
// One version code with the Tauri bundle configuration.
@Suppress("UNCHECKED_CAST")
val networkVersionCode = ((groovy.json.JsonSlurper().parse(rootProject.file("../src-tauri/tauri.conf.json")) as Map<String, Any>)
    .let { it["bundle"] as Map<String, Any> }
    .let { it["android"] as Map<String, Any> }["versionCode"] as Number).toInt()

// A release keystore when configured; else, for local builds only, the debug one.
val signing = Properties().apply {
    rootProject.file("keystore.properties").takeIf { it.isFile }?.inputStream()?.use(::load)
}
val localDebugSigning = providers.gradleProperty("ratspeakLocalDebugSigning").orNull == "true"
// Releases ship one APK per ABI (`-PratspeakAbiSplits=true`), after building all three.
val abiSplits = providers.gradleProperty("ratspeakAbiSplits").orNull == "true"

android {
    namespace = "org.ratspeak.core.app"
    compileSdk = 36
    defaultConfig {
        applicationId = "org.ratspeak.core"
        minSdk = 28
        targetSdk = 36
        versionCode = networkVersionCode
        versionName = networkVersion
    }
    signingConfigs {
        if (signing.containsKey("storeFile")) {
            create("release") {
                storeFile = rootProject.file(signing.getProperty("storeFile"))
                storePassword = signing.getProperty("storePassword")
                keyAlias = signing.getProperty("keyAlias")
                keyPassword = signing.getProperty("keyPassword")
            }
        } else if (localDebugSigning) {
            create("release") {
                storeFile = file("${System.getProperty("user.home")}/.android/debug.keystore")
                storePassword = "android"
                keyAlias = "androiddebugkey"
                keyPassword = "android"
            }
        }
    }
    buildTypes {
        getByName("release") {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
            signingConfig = signingConfigs.findByName("release")
        }
    }
    if (abiSplits) {
        splits {
            abi {
                isEnable = true
                reset()
                include("arm64-v8a", "armeabi-v7a", "x86_64")
                isUniversalApk = false
            }
        }
    }
    kotlinOptions {
        jvmTarget = "1.8"
    }
    lint {
        abortOnError = true
        warningsAsErrors = true
        disable += setOf("AndroidGradlePluginVersion", "GradleDependency")
    }
}

dependencies {
    implementation(project(":network-client"))
    implementation(project(":network-host"))
    implementation(project(":network-ui"))
    implementation("com.google.android.material:material:1.12.0")
    testImplementation("junit:junit:4.13.2")
}

// The notices the desktop bundles carry (tauri.conf.json's bundle.resources), as assets:
// the host links opus, codec2 and btleplug.
val noticesDir = layout.buildDirectory.dir("generated/notices")
val bundleNotices = tasks.register<Copy>("bundleNotices") {
    val srcTauri = rootProject.file("../src-tauri")
    @Suppress("UNCHECKED_CAST")
    val resources = ((groovy.json.JsonSlurper().parse(File(srcTauri, "tauri.conf.json")) as Map<String, Any>)
        .let { it["bundle"] as Map<String, Any> }["resources"] as Map<String, String>)
    resources.forEach { (source, target) ->
        from(File(srcTauri, source)) {
            into(target.substringBeforeLast('/', ""))
            rename { target.substringAfterLast('/') }
        }
    }
    into(noticesDir)
}
android.sourceSets["main"].assets.srcDir(noticesDir)
tasks.named("preBuild") { dependsOn(bundleNotices) }

// A release package carries the trusted signers' pins (android/trusted-signers.properties).
tasks.matching { (it.name.startsWith("assemble") || it.name.startsWith("bundle")) && it.name.endsWith("Release") }
    .configureEach { dependsOn(":network-client:checkTrustedSigners") }
