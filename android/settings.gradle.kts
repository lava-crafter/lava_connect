pluginManagement { repositories { google(); mavenCentral(); gradlePluginPortal() } }
dependencyResolutionManagement { repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS); repositories { google(); mavenCentral() } }
rootProject.name = "LavaConnect"
include(":app")

// The sync contract with Lava Note. Its Android Gradle plugin must have the version of this build.
val pluginApi = file("../../lava_plugin_api")
require(pluginApi.resolve("settings.gradle.kts").isFile) {
    "Clone https://github.com/Eric-1029/lava_plugin_api next to this repository, at ${pluginApi.canonicalPath}"
}
includeBuild(pluginApi)
