import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    kotlin("jvm") version "2.3.21"
    application
}

application.mainClass = "CheckKt"
kotlin.compilerOptions.jvmTarget = JvmTarget.JVM_1_8
java.targetCompatibility = JavaVersion.VERSION_1_8
