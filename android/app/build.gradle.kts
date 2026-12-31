plugins {
    alias(libs.plugins.application)
    alias(libs.plugins.kotlin)
    alias(libs.plugins.compose)
}

val generated = layout.buildDirectory.dir("generated/source/uniffi/main/kotlin")
val rustLibs = layout.buildDirectory.dir("rustJniLibs")
val host = layout.buildDirectory.dir("hostJniLib")
val rustFfi by tasks.registering(Exec::class) {
    workingDir(rootDir)
    commandLine("./build-rust-ffi.sh")
    // Cargo owns freshness, including transitive workspace dependencies.
    outputs.dirs(generated, rustLibs, host)
    outputs.upToDateWhen { false }
}
tasks.named("preBuild").configure { dependsOn(rustFfi) }

android {
    namespace = "com.localdesk.android"
    compileSdk = 35
    buildToolsVersion = "35.0.0"
    defaultConfig {
        applicationId = "com.localdesk.android"
        minSdk = 28
        targetSdk = 35
        versionCode = 8
        versionName = "1.18.3"
        ndk.abiFilters += "arm64-v8a"
    }
    buildFeatures { compose = true }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    sourceSets["main"].apply {
        java.srcDir(generated)
        jniLibs.srcDir(rustLibs)
    }
    packaging.jniLibs {
        useLegacyPackaging = false
        keepDebugSymbols += "**/*.so"
    }
    lint {
        abortOnError = true
        warningsAsErrors = true
        // LocalDesk delivers arm64-v8a only. ChromeOS ABI support is irrelevant.
        disable += "ChromeOsAbiSupport"
    }
}

kotlin {
    compilerOptions {
        allWarningsAsErrors.set(true)
    }
}

dependencies {
    implementation(libs.core)
    implementation(libs.annotation)
    implementation(libs.activity)
    implementation(libs.runtime)
    implementation(libs.state)
    implementation(libs.viewmodel)
    implementation(platform(libs.bom))
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.foundation:foundation")
    implementation("androidx.compose.ui:ui-tooling-preview")
    implementation("net.java.dev.jna:jna:${libs.versions.jna.get()}@aar")
    testImplementation("net.java.dev.jna:jna:${libs.versions.jna.get()}")
    testImplementation(libs.junit)
    testImplementation(libs.coroutines)
}

tasks.withType<Test>().configureEach {
    systemProperty("jna.library.path", host.get().asFile.absolutePath)
    listOf("localdesk.e2e.required", "localdesk.e2e.hostBin", "localdesk.e2e.requireHw").forEach { key ->
        System.getProperty(key)?.let { systemProperty(key, it) }
    }
    inputs.file(host.map { it.file("liblocaldesk_ffi.so") })
    outputs.upToDateWhen { false }
    testLogging { events("passed", "failed", "skipped") }
}
