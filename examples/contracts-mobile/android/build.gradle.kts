plugins {
    id("com.android.library")
    kotlin("android")
}

android {
    namespace = "com.example.wallet"
    compileSdk = 35
    defaultConfig {
        minSdk = 24
    }
    sourceSets["main"].java.srcDirs("src/main/kotlin", "generated")
    sourceSets["main"].jniLibs.srcDirs("jniLibs")
}

dependencies {
    implementation("net.java.dev.jna:jna:5.14.0@aar")
}
