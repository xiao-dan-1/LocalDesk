package com.localdesk.android

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import org.junit.Assert.*
import org.junit.Test
import org.w3c.dom.Element

class BackupRulesTest {
    private val parser = DocumentBuilderFactory.newInstance().newDocumentBuilder()
    private fun read(name: String) = parser.parse(File("src/main/$name.xml")).documentElement
    private fun child(root: Element, tag: String): Element {
        val matches = root.getElementsByTagName(tag)
        assertEquals(1, matches.length)
        return matches.item(0) as Element
    }

    private fun checkExclusions(root: Element) {
        val required = setOf("root", "file", "database", "sharedpref", "external",
            "device_root", "device_file", "device_database", "device_sharedpref")
        val exclusions = root.getElementsByTagName("exclude")
        assertEquals(required, (0 until exclusions.length).map {
            val exclude = exclusions.item(it) as Element
            assertEquals(".", exclude.getAttribute("path"))
            exclude.getAttribute("domain")
        }.toSet())
        assertEquals(0, root.getElementsByTagName("include").length)
    }

    @Test fun backupAndTransferDisabled() {
        val app = child(read("AndroidManifest"), "application")
        assertEquals("false", app.getAttribute("android:allowBackup"))
        assertEquals("@xml/data_extraction_rules", app.getAttribute("android:dataExtractionRules"))
        assertEquals("@xml/backup_rules", app.getAttribute("android:fullBackupContent"))
        val rules = read("res/xml/data_extraction_rules")
        checkExclusions(child(rules, "cloud-backup"))
        checkExclusions(child(rules, "device-transfer"))
        checkExclusions(read("res/xml/backup_rules"))
    }
}
