package com.localdesk.android.session

import java.net.Inet6Address
import java.net.InetAddress

/** Rust accepts a numeric SocketAddr. Unbracketed IPv6 always uses the default port. */
fun normalizeAddress(value: String): String? {
    val raw = value.trim()
    val bracket = raw.startsWith('[')
    val ipv6 = raw.count { it == ':' } > 1
    val host = when {
        bracket -> raw.substringAfter('[').substringBefore(']')
        ipv6 -> raw
        else -> raw.substringBefore(':')
    }
    val suffix = when {
        bracket -> raw.substringAfter(']', "invalid")
        ipv6 -> ""
        else -> raw.removePrefix(host)
    }
    if (suffix.isNotEmpty() && !suffix.matches(Regex(":[0-9]{1,5}"))) return null
    val port = if (suffix.isEmpty()) 9876 else suffix.drop(1).toInt()
    if (port !in 1..65535) return null
    if (ipv6) {
        if (!host.contains(':') || !host.matches(Regex("[0-9a-fA-F:.]+"))) return null
        if (runCatching { InetAddress.getByName(host) }.getOrNull() !is Inet6Address) return null
        return "[$host]:$port"
    }
    val parts = host.split('.')
    if (bracket || parts.size != 4 || parts.any { !it.matches(Regex("0|[1-9][0-9]{0,2}")) || it.toInt() > 255 }) return null
    return "$host:$port"
}
