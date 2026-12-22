package org.ratspeak.core.client

import android.os.ParcelFileDescriptor
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import android.system.StructPollfd
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import kotlin.concurrent.thread

/**
 * The hand-over's listing from version 2: every folder and regular file under
 * a profile entry, so empty folders come across too. One UTF-8 line each,
 * `d <path>` or `f <path>`, then `end <count>`; a listing without its end
 * line was cut short.
 */
object RatspeakHandoverManifest {
    /** The hand-over this build speaks. */
    const val VERSION = 3
    /** The first that streams this listing. */
    const val STREAMED_FROM = 2
    /** The first whose profile may be encrypted, and brings what opens it. */
    const val SECRETS_FROM = 3
    /** A listing that sends nothing for this long has stalled. */
    const val QUIET_MS = 60_000

    data class Entry(val path: String, val folder: Boolean)

    fun write(entries: List<Entry>, output: OutputStream) {
        val writer = output.bufferedWriter(Charsets.UTF_8)
        for (entry in entries) {
            if ('\n' in entry.path || '\r' in entry.path) throw IOException("a listed path holds a line break")
            writer.write(if (entry.folder) "d " else "f ")
            writer.write(entry.path)
            writer.write("\n")
        }
        writer.write("end ${entries.size}\n")
        writer.flush()
    }

    fun read(input: InputStream): List<Entry> {
        val entries = mutableListOf<Entry>()
        val reader = input.bufferedReader(Charsets.UTF_8)
        while (true) {
            val line = reader.readLine() ?: throw IOException("the listing was cut short")
            when {
                line.startsWith("d ") -> entries += Entry(line.substring(2), folder = true)
                line.startsWith("f ") -> entries += Entry(line.substring(2), folder = false)
                line == "end ${entries.size}" -> return entries
                else -> throw IOException("the listing is malformed")
            }
        }
    }

    /** Ratspeak Core's side: [read] from `pipe`, failing once it stays quiet for [QUIET_MS]. */
    fun read(pipe: ParcelFileDescriptor): List<Entry> =
        ParcelFileDescriptor.AutoCloseInputStream(pipe).use { input ->
            read(QuietInputStream(input, QUIET_MS) { ms -> readable(pipe, ms) })
        }

    private fun readable(pipe: ParcelFileDescriptor, ms: Int): Boolean {
        val poll = StructPollfd().apply {
            fd = pipe.fileDescriptor
            events = OsConstants.POLLIN.toShort()
        }
        while (true) {
            try {
                return Os.poll(arrayOf(poll), ms) > 0
            } catch (error: ErrnoException) {
                if (error.errno != OsConstants.EINTR) throw IOException("the listing could not be read", error)
            }
        }
    }

    /** `input`, whose every read first waits up to `quietMs` for data (`ready`), else fails. */
    class QuietInputStream(
        private val input: java.io.InputStream,
        private val quietMs: Int,
        private val ready: (Int) -> Boolean,
    ) : java.io.InputStream() {
        override fun read(): Int {
            await()
            return input.read()
        }

        override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
            await()
            return input.read(buffer, offset, length)
        }

        override fun close() = input.close()

        private fun await() {
            if (!ready(quietMs)) throw IOException("the listing stalled")
        }
    }

    /** Ratspeak's side: the read end of a pipe [write] fills from a thread of its own. */
    fun serve(entries: List<Entry>): ParcelFileDescriptor {
        val (read, write) = ParcelFileDescriptor.createPipe()
        thread(name = "handover-manifest") {
            try {
                ParcelFileDescriptor.AutoCloseOutputStream(write).use { write(entries, it) }
            } catch (_: Exception) {
                // Core stopped reading; without the end line it refuses the listing.
            }
        }
        return read
    }
}
