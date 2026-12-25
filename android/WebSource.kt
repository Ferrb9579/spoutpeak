package io.github.ferrb9579.spoutpeak

import android.net.Uri
import androidx.media3.common.C
import androidx.media3.common.PlaybackException
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.BaseDataSource
import androidx.media3.datasource.DataSource
import androidx.media3.datasource.DataSourceException
import androidx.media3.datasource.DataSpec
import androidx.media3.datasource.DefaultHttpDataSource
import androidx.media3.datasource.HttpDataSource
import androidx.media3.datasource.TransferListener
import java.io.BufferedInputStream
import java.io.EOFException
import java.io.IOException
import java.io.InputStream
import java.io.InterruptedIOException
import java.net.InetSocketAddress
import java.net.Socket
import java.net.SocketTimeoutException
import java.net.URI
import javax.net.ssl.SSLSocket
import javax.net.ssl.SSLSocketFactory

/**
 * Reads streams from the web. HTTPS goes through Android's client. Android refuses that client
 * plain HTTP, which Spoutpeak's own torrent server and many addons use, so [SocketSource] reads it.
 */
@UnstableApi
internal class WebSource private constructor(
    private val https: DefaultHttpDataSource,
    private val headers: Map<String, String>,
) : DataSource {
    private val listeners = ArrayList<TransferListener>()
    private var open: DataSource? = null

    override fun addTransferListener(listener: TransferListener) {
        listeners += listener
        https.addTransferListener(listener)
    }

    override fun open(spec: DataSpec): Long {
        if (spec.uri.scheme.equals("https", ignoreCase = true)) {
            open = https
            try {
                return https.open(spec)
            } catch (error: HttpDataSource.HttpDataSourceException) {
                // It does not follow a redirect to plain HTTP.
                if (error.message?.contains("cross-protocol") != true) throw error
                https.close()
            }
        }
        val plain = SocketSource(headers)
        listeners.forEach(plain::addTransferListener)
        open = plain
        return plain.open(spec)
    }

    override fun read(buffer: ByteArray, offset: Int, length: Int): Int =
        checkNotNull(open).read(buffer, offset, length)

    override fun getUri(): Uri? = open?.uri

    override fun getResponseHeaders(): Map<String, List<String>> = open?.responseHeaders ?: emptyMap()

    override fun close() {
        open?.close()
        open = null
    }

    class Factory(private val headers: Map<String, String>) : DataSource.Factory {
        private val https = DefaultHttpDataSource.Factory()
            .setDefaultRequestProperties(headers)
            .setUserAgent(headers.entries.firstOrNull { it.key.equals("user-agent", true) }?.value ?: AGENT)
            .setConnectTimeoutMs(CONNECT_MS)
            .setReadTimeoutMs(READ_MS)

        override fun createDataSource(): DataSource = WebSource(https.createDataSource(), headers)
    }
}

private const val AGENT = "Spoutpeak"
private const val CONNECT_MS = 10_000
private const val READ_MS = 20_000

/** One HTTP/1.1 request at a time over a socket of its own, with redirects and byte ranges. */
@UnstableApi
private class SocketSource(private val headers: Map<String, String>) : BaseDataSource(true) {
    private var socket: Socket? = null
    private var body: InputStream? = null
    private var address: Uri? = null
    private var received: Map<String, List<String>> = emptyMap()
    private var left = C.LENGTH_UNSET.toLong()
    private var hasStarted = false

    override fun open(spec: DataSpec): Long {
        transferInitializing(spec)
        try {
            return request(spec)
        } catch (error: HttpDataSource.HttpDataSourceException) {
            throw error
        } catch (error: DataSourceException) {
            throw error
        } catch (error: IOException) {
            throw HttpDataSource.HttpDataSourceException(
                error,
                spec,
                PlaybackException.ERROR_CODE_IO_NETWORK_CONNECTION_FAILED,
                HttpDataSource.HttpDataSourceException.TYPE_OPEN,
            )
        }
    }

    private fun request(spec: DataSpec): Long {
        var target = URI(spec.uri.toString())
        repeat(MAX_REDIRECTS) {
            val (status, reason) = ask(target, spec)
            val location = received["location"]?.firstOrNull()
            if (status in REDIRECTS && location != null) {
                target = target.resolve(location.replace(" ", "%20"))
                disconnect()
                return@repeat
            }
            address = Uri.parse(target.toString())
            if (status == 416 && total() == spec.position) {
                left = 0
                transferStarted(spec)
                hasStarted = true
                return 0
            }
            if (status !in 200..299) {
                throw HttpDataSource.InvalidResponseCodeException(
                    status,
                    reason,
                    if (status == 416) {
                        DataSourceException(PlaybackException.ERROR_CODE_IO_READ_POSITION_OUT_OF_RANGE)
                    } else {
                        null
                    },
                    received,
                    spec,
                    ByteArray(0),
                )
            }
            val isChunked = received["transfer-encoding"]?.any { it.contains("chunked", true) } == true
            val stream = checkNotNull(body)
            if (isChunked) body = Chunks(stream)
            val length = received["content-length"]?.firstOrNull()?.trim()?.toLongOrNull()
                .takeUnless { isChunked } ?: C.LENGTH_UNSET.toLong()
            // A server that ignores ranges sends the file from its start.
            val skip = if (status == 200) spec.position else 0
            skipFully(checkNotNull(body), skip)
            left = when {
                spec.length != C.LENGTH_UNSET.toLong() -> spec.length
                length != C.LENGTH_UNSET.toLong() -> length - skip
                else -> C.LENGTH_UNSET.toLong()
            }
            transferStarted(spec)
            hasStarted = true
            return left
        }
        throw IOException("too many redirects")
    }

    /** Sends the request and reads the answer up to its body. */
    private fun ask(target: URI, spec: DataSpec): Pair<Int, String> {
        val isSecure = target.scheme.equals("https", ignoreCase = true)
        val host = target.host ?: throw IOException("the address has no host")
        val port = if (target.port > 0) target.port else if (isSecure) 443 else 80
        val plain = Socket()
        socket = plain
        plain.connect(InetSocketAddress(host.removeSurrounding("[", "]"), port), CONNECT_MS)
        val connection = if (isSecure) {
            val secured = SSLSocketFactory.getDefault() as SSLSocketFactory
            (secured.createSocket(plain, host, port, true) as SSLSocket).apply {
                soTimeout = CONNECT_MS
                sslParameters = sslParameters.apply { endpointIdentificationAlgorithm = "HTTPS" }
                startHandshake()
            }
        } else {
            plain
        }
        socket = connection
        // A torrent's next piece can take minutes, and the wait is shown.
        val patience = if (host == "127.0.0.1") Long.MAX_VALUE else READ_MS.toLong()
        val stream = BufferedInputStream(PatientStream(connection, patience), 64 * 1024)
        body = stream

        val fields = linkedMapOf("user-agent" to AGENT, "accept" to "*/*")
        for ((name, value) in headers + spec.httpRequestHeaders) fields[name.lowercase()] = value
        fields["host"] = if (target.port > 0) "$host:$port" else host
        fields["accept-encoding"] = "identity"
        fields["connection"] = "close"
        if (spec.position > 0 || spec.length != C.LENGTH_UNSET.toLong()) {
            val end = if (spec.length != C.LENGTH_UNSET.toLong()) spec.position + spec.length - 1 else null
            fields["range"] = "bytes=${spec.position}-${end ?: ""}"
        }
        val path = (target.rawPath.takeUnless { it.isNullOrEmpty() } ?: "/") +
            (target.rawQuery?.let { "?$it" } ?: "")
        val head = StringBuilder("GET $path HTTP/1.1\r\n")
        for ((name, value) in fields) {
            head.append(name).append(": ").append(value.replace(Regex("[\r\n]"), " ")).append("\r\n")
        }
        connection.getOutputStream().apply {
            write(head.append("\r\n").toString().toByteArray())
            flush()
        }

        val status = readLine(stream).split(' ', limit = 3)
        val code = status.getOrNull(1)?.toIntOrNull() ?: throw IOException("not an HTTP server")
        val answer = LinkedHashMap<String, MutableList<String>>()
        while (true) {
            val line = readLine(stream)
            if (line.isEmpty()) break
            val name = line.substringBefore(':').trim().lowercase()
            answer.getOrPut(name) { ArrayList() } += line.substringAfter(':', "").trim()
        }
        received = answer
        return code to status.getOrElse(2) { "" }
    }

    /** The whole file's size, from `Content-Range: bytes 0-1/size`. */
    private fun total(): Long? =
        received["content-range"]?.firstOrNull()?.substringAfterLast('/')?.toLongOrNull()

    override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
        if (length == 0) return 0
        if (left == 0L) return C.RESULT_END_OF_INPUT
        val wanted = if (left > 0) minOf(length.toLong(), left).toInt() else length
        val count = try {
            checkNotNull(body).read(buffer, offset, wanted)
        } catch (error: InterruptedIOException) {
            throw error
        } catch (error: IOException) {
            throw DataSourceException(error, PlaybackException.ERROR_CODE_IO_NETWORK_CONNECTION_FAILED)
        }
        if (count < 0) {
            if (left > 0) {
                throw DataSourceException(EOFException(), PlaybackException.ERROR_CODE_IO_NETWORK_CONNECTION_FAILED)
            }
            return C.RESULT_END_OF_INPUT
        }
        if (left > 0) left -= count
        bytesTransferred(count)
        return count
    }

    override fun getUri(): Uri? = address

    override fun getResponseHeaders(): Map<String, List<String>> = received

    override fun close() {
        disconnect()
        address = null
        if (hasStarted) {
            hasStarted = false
            transferEnded()
        }
    }

    private fun disconnect() {
        try {
            socket?.close()
        } catch (_: IOException) {
            // It is gone either way.
        }
        socket = null
        body = null
    }

    private companion object {
        const val MAX_REDIRECTS = 10
        const val MAX_LINE = 64 * 1024
        val REDIRECTS = setOf(301, 302, 303, 307, 308)

        fun readLine(stream: InputStream): String {
            val line = StringBuilder()
            while (true) {
                val next = stream.read()
                if (next < 0) throw EOFException("the server closed the connection")
                if (next == '\n'.code) return line.removeSuffix("\r").toString()
                if (line.length >= MAX_LINE) throw IOException("the answer is not HTTP")
                line.append(next.toChar())
            }
        }

        fun skipFully(stream: InputStream, count: Long) {
            var left = count
            val scratch = ByteArray(32 * 1024)
            while (left > 0) {
                val read = stream.read(scratch, 0, minOf(left, scratch.size.toLong()).toInt())
                if (read < 0) {
                    throw DataSourceException(PlaybackException.ERROR_CODE_IO_READ_POSITION_OUT_OF_RANGE)
                }
                left -= read
            }
        }
    }

    /** Waits up to [patience] for data, but gives up at once when the player cancels the load. */
    private class PatientStream(socket: Socket, private val patience: Long) : InputStream() {
        private val inner = socket.apply { soTimeout = 250 }.getInputStream()
        private val single = ByteArray(1)

        override fun read(): Int = if (read(single, 0, 1) < 0) -1 else single[0].toInt() and 0xff

        override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
            val started = System.nanoTime()
            while (true) {
                if (Thread.currentThread().isInterrupted) throw InterruptedIOException()
                try {
                    return inner.read(buffer, offset, length)
                } catch (error: SocketTimeoutException) {
                    if ((System.nanoTime() - started) / 1_000_000 > patience) throw error
                }
            }
        }
    }

    /** A body sent as `size in hex, data` until a chunk of size zero. */
    private class Chunks(private val inner: InputStream) : InputStream() {
        private var left = 0L
        private var isFirst = true
        private var isDone = false
        private val single = ByteArray(1)

        override fun read(): Int = if (read(single, 0, 1) < 0) -1 else single[0].toInt() and 0xff

        override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
            if (left == 0L && !isDone) {
                if (!isFirst) readLine(inner)
                isFirst = false
                left = readLine(inner).substringBefore(';').trim().toLongOrNull(16)
                    ?: throw IOException("a broken chunk")
                isDone = left == 0L
            }
            if (isDone) return -1
            val count = inner.read(buffer, offset, minOf(length.toLong(), left).toInt())
            if (count < 0) throw EOFException()
            left -= count
            return count
        }
    }
}
