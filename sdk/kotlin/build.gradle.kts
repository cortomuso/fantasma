import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    // An app can use a library made with the next Kotlin version at most, so an older version here suits more apps.
    kotlin("jvm") version "2.3.21"
    kotlin("plugin.serialization") version "2.3.21"
    `maven-publish`
}

dependencies {
    api("com.squareup.okhttp3:okhttp:5.5.1")
    api("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
    // 1.12 needs Kotlin 2.4.
    api("org.jetbrains.kotlinx:kotlinx-serialization-json:1.11.0")
}

kotlin.compilerOptions {
    jvmTarget = JvmTarget.JVM_1_8
    freeCompilerArgs.add("-Xjdk-release=1.8")
    // The generated code is not ours to clean.
    suppressWarnings = true
}
java {
    sourceCompatibility = JavaVersion.VERSION_1_8
    targetCompatibility = JavaVersion.VERSION_1_8
    withSourcesJar()
}

// Maven Central asks for a javadoc jar and accepts a README in it. The KDoc is in the sources jar.
val javadocJar by tasks.registering(Jar::class) {
    archiveClassifier = "javadoc"
    from("README.md")
}
tasks.withType<Jar> {
    metaInf { from("../LICENSE") }
}

publishing {
    repositories {
        maven(providers.gradleProperty("repository")) { name = "folder" }
    }
    publications.create<MavenPublication>("fantasma") {
        from(components["java"])
        artifact(javadocJar)
        pom {
            name = "Fantasma"
            description = "The league API of a Fantasma server, for Android and the JVM"
            url = "https://github.com/cortomuso/fantasma/tree/main/sdk/kotlin#readme"
            licenses {
                license {
                    name = "MIT License"
                    url = "https://github.com/cortomuso/fantasma/blob/main/sdk/LICENSE"
                }
            }
            developers {
                developer {
                    name = "The Fantasma authors"
                    url = "https://github.com/cortomuso"
                }
            }
            scm {
                connection = "scm:git:https://github.com/cortomuso/fantasma.git"
                developerConnection = "scm:git:ssh://git@github.com/cortomuso/fantasma.git"
                url = "https://github.com/cortomuso/fantasma"
            }
        }
    }
}
