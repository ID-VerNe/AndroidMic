package io.github.teamclouday.androidMic.domain.streaming

import Message.Messages
import com.google.protobuf.InvalidProtocolBufferException
import io.github.teamclouday.androidMic.utils.toBigEndianU32

/** Decoded on-demand control message sent from the PC after the handshake. */
sealed interface CaptureMessage {

    data class Hello(
        val protocolVersion: Int,
        val capabilities: Int,
        val nonce: Int,
        val captureEnabled: Boolean,
    ) : CaptureMessage

    data class Control(val enabled: Boolean) : CaptureMessage

    /** PC asks for the persistent phone identity (new PC builds only). */
    data object IdentityRequest : CaptureMessage

    /** PC refused this phone, usually because another phone is the target. */
    data class Reject(val reason: Int) : CaptureMessage

    companion object {
        const val PROTOCOL_VERSION = 1

        /** capability bit 0: on-demand capture supported by the phone */
        const val CAPABILITY_ON_DEMAND = 1

        /** capability bit 1: 音频包携带 seq 与采集时间戳，可参与多路混音 */
        const val CAPABILITY_TIMESTAMPED_AUDIO = 2

        /** 身份帧魔数，与 PC 端 `IDENTITY_MAGIC` 保持一致 */
        val IDENTITY_MAGIC = byteArrayOf(0x41, 0x4D, 0x49, 0x44) // "AMID"

        const val IDENTITY_PROTOCOL_VERSION = 1

        // control frames are tiny; guard against a bogus length prefix
        const val MAX_CONTROL_FRAME_PAYLOAD = 1024
    }
}

/** True when the hello protocol version is one the phone understands. */
fun isSupportedProtocolVersion(version: Int): Boolean =
    version == CaptureMessage.PROTOCOL_VERSION

/** True when a control frame payload length is within the accepted bounds. */
fun isValidControlFrameLength(len: Int): Boolean =
    len in 1..CaptureMessage.MAX_CONTROL_FRAME_PAYLOAD

/** Parse a CaptureEnvelope payload (length prefix already stripped). Null if unparseable or empty. */
fun parseCaptureEnvelope(payload: ByteArray): CaptureMessage? {
    val envelope = try {
        Messages.CaptureEnvelope.parseFrom(payload)
    } catch (_: InvalidProtocolBufferException) {
        return null
    }

    return when (envelope.payloadCase) {
        Messages.CaptureEnvelope.PayloadCase.HELLO -> {
            val hello = envelope.hello
            CaptureMessage.Hello(
                protocolVersion = hello.protocolVersion,
                capabilities = hello.capabilities,
                nonce = hello.nonce,
                captureEnabled = hello.captureEnabled,
            )
        }

        Messages.CaptureEnvelope.PayloadCase.CONTROL ->
            CaptureMessage.Control(envelope.control.enabled)

        Messages.CaptureEnvelope.PayloadCase.IDENTITY_REQUEST ->
            CaptureMessage.IdentityRequest

        Messages.CaptureEnvelope.PayloadCase.REJECT ->
            CaptureMessage.Reject(envelope.reject.reasonValue)

        // 手机端不会收到 PC 的 ClientHello；未知/不适用字段一律忽略。
        Messages.CaptureEnvelope.PayloadCase.CLIENT_HELLO,
        Messages.CaptureEnvelope.PayloadCase.PAYLOAD_NOT_SET,
        null -> null
    }
}

/** True when the payload is a magic-prefixed identity frame (ClientHello / Reject). */
fun hasIdentityMagic(payload: ByteArray): Boolean =
    payload.size >= CaptureMessage.IDENTITY_MAGIC.size &&
        CaptureMessage.IDENTITY_MAGIC.indices.all {
            payload[it] == CaptureMessage.IDENTITY_MAGIC[it]
        }

/**
 * Build a magic-prefixed ClientHello. The magic keeps it from ever being
 * mistaken for an audio packet by an older PC; new PCs only ask for it.
 */
fun buildClientHello(
    clientId: String,
    name: String,
    model: String,
    transportHint: String,
): ByteArray {
    val hello = Messages.ClientHello.newBuilder()
        .setClientId(clientId)
        .setName(name)
        .setModel(model)
        .setTransportHint(transportHint)
        .setProtocolVersion(CaptureMessage.IDENTITY_PROTOCOL_VERSION)
        .build()

    return CaptureMessage.IDENTITY_MAGIC + hello.toByteArray()
}

/** Parse a magic-prefixed CaptureReject; null when the frame is not a valid reject. */
fun parseIdentityReject(payload: ByteArray): Int? {
    if (!hasIdentityMagic(payload)) return null
    val body = payload.copyOfRange(CaptureMessage.IDENTITY_MAGIC.size, payload.size)
    val reject = try {
        Messages.CaptureReject.parseFrom(body)
    } catch (_: InvalidProtocolBufferException) {
        return null
    }
    return reject.reasonValue
}

/** Frame a payload with the 4-byte big-endian length prefix used on the wire. */
fun frameCapturePayload(payload: ByteArray): ByteArray {
    val out = ByteArray(4 + payload.size)
    System.arraycopy(payload.size.toBigEndianU32(), 0, out, 0, 4)
    System.arraycopy(payload, 0, out, 4, payload.size)
    return out
}

/** Read a 4-byte big-endian unsigned 32-bit length from [bytes] at [offset]. */
fun readBigEndianU32(bytes: ByteArray, offset: Int = 0): Int =
    ((bytes[offset].toInt() and 0xFF) shl 24) or
        ((bytes[offset + 1].toInt() and 0xFF) shl 16) or
        ((bytes[offset + 2].toInt() and 0xFF) shl 8) or
        (bytes[offset + 3].toInt() and 0xFF)

/** Build the CaptureHelloAck replied as the first post-handshake frame. */
fun buildCaptureHelloAck(nonce: Int): Messages.CaptureHelloAck =
    Messages.CaptureHelloAck.newBuilder()
        .setProtocolVersion(CaptureMessage.PROTOCOL_VERSION)
        .setCapabilities(
            CaptureMessage.CAPABILITY_ON_DEMAND or
                CaptureMessage.CAPABILITY_TIMESTAMPED_AUDIO
        )
        .setNonce(nonce)
        .build()
