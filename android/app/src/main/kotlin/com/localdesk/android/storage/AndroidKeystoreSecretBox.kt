package com.localdesk.android.storage

import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties.*
import java.security.KeyStore
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey

class AndroidKeystoreSecretBox : AesGcmSecretBox() {
    override fun key(create: Boolean): SecretKey = synchronized(AndroidKeystoreSecretBox::class.java) {
        val provider = "AndroidKeyStore"
        val alias = "localdesk.knownHosts.v1"
        val store = KeyStore.getInstance(provider).apply { load(null) }
        val existing = store.getKey(alias, null)
        if (existing != null) return@synchronized existing as SecretKey
        check(create)
        KeyGenerator.getInstance(KEY_ALGORITHM_AES, provider).apply {
            init(KeyGenParameterSpec.Builder(alias, PURPOSE_ENCRYPT or PURPOSE_DECRYPT)
                .setBlockModes(BLOCK_MODE_GCM)
                .setEncryptionPaddings(ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .setRandomizedEncryptionRequired(true)
                .build())
        }.generateKey()
    }
}
