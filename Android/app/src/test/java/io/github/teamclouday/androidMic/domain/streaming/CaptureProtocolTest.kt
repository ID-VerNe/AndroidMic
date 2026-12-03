package io.github.teamclouday.androidMic.domain.streaming

import Message.Messages
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class CaptureProtocolTest {

    @Test
    fun `hello envelope parses back to the original fields`() {
        val hello = Messages.CaptureHello.newBuilder()
            .setProtocolVersion(CaptureMessage.PROTOCOL_VERSION)
            .setCapabilities(CaptureMessage.CAPABILITY_ON_DEMAND)
            .setNonce(42)
            .setCaptureEnabled(true)
            .build()
        val envelope = Messages.CaptureEnvelope.newBuilder().setHello(hello).build()

        val parsed = parseCaptureEnvelope(envelope.toByteArray()) as CaptureMessage.Hello
        assertEquals(CaptureMessage.PROTOCOL_VERSION, parsed.protocolVersion)
        assertEquals(CaptureMessage.CAPABILITY_ON_DEMAND, parsed.capabilities)
        assertEquals(42, parsed.nonce)
        assertTrue(parsed.captureEnabled)
    }

    @Test
    fun `control envelope parses the enabled flag`() {
        val envelope = Messages.CaptureEnvelope.newBuilder()
            .setControl(Messages.CaptureControl.newBuilder().setEnabled(false).build())
            .build()

        val parsed = parseCaptureEnvelope(envelope.toByteArray()) as CaptureMessage.Control
        assertFalse(parsed.enabled)
    }

    @Test
    fun `length prefix frames payload and decodes back`() {
        val payload = byteArrayOf(1, 2, 3, 127, -128)
        val frame = frameCapturePayload(payload)

        assertEquals(4 + payload.size, frame.size)
        assertEquals(payload.size, readBigEndianU32(frame))
        assertArrayEquals(payload, frame.copyOfRange(4, frame.size))
    }

    @Test
    fun `ack keeps the hello nonce and protocol version`() {
        val ack = buildCaptureHelloAck(42)

        assertEquals(42, ack.nonce)
        assertEquals(CaptureMessage.PROTOCOL_VERSION, ack.protocolVersion)
        assertEquals(
            CaptureMessage.CAPABILITY_ON_DEMAND or CaptureMessage.CAPABILITY_TIMESTAMPED_AUDIO,
            ack.capabilities,
        )
    }

    @Test
    fun `only protocol version 1 is supported`() {
        assertTrue(isSupportedProtocolVersion(CaptureMessage.PROTOCOL_VERSION))
        assertFalse(isSupportedProtocolVersion(0))
        assertFalse(isSupportedProtocolVersion(2))
        assertFalse(isSupportedProtocolVersion(-1))
    }

    @Test
    fun `control frame length rejects zero, negative and oversized prefixes`() {
        assertTrue(isValidControlFrameLength(1))
        assertTrue(isValidControlFrameLength(CaptureMessage.MAX_CONTROL_FRAME_PAYLOAD))
        assertFalse(isValidControlFrameLength(0))
        assertFalse(isValidControlFrameLength(-1))
        assertFalse(isValidControlFrameLength(CaptureMessage.MAX_CONTROL_FRAME_PAYLOAD + 1))
    }

    @Test
    fun `garbage payload parses to null`() {
        assertNull(parseCaptureEnvelope(byteArrayOf(1, 2, 3, 4, 5)))
    }

    @Test
    fun `empty payload parses to null`() {
        assertNull(parseCaptureEnvelope(ByteArray(0)))
    }

    @Test
    fun `identity request envelope parses`() {
        val envelope = Messages.CaptureEnvelope.newBuilder()
            .setIdentityRequest(Messages.IdentityRequest.getDefaultInstance())
            .build()

        assertTrue(parseCaptureEnvelope(envelope.toByteArray()) is CaptureMessage.IdentityRequest)
    }

    @Test
    fun `reject envelope parses the reason`() {
        val envelope = Messages.CaptureEnvelope.newBuilder()
            .setReject(
                Messages.CaptureReject.newBuilder()
                    .setReason(Messages.RejectReason.NOT_TARGET)
                    .build()
            )
            .build()

        val parsed = parseCaptureEnvelope(envelope.toByteArray()) as CaptureMessage.Reject
        assertEquals(Messages.RejectReason.NOT_TARGET_VALUE, parsed.reason)
    }

    @Test
    fun `client hello is magic prefixed and round trips`() {
        val payload = buildClientHello("phone-uuid", "MI 9", "MI 9", "usb")

        assertTrue(hasIdentityMagic(payload))
        val hello = Messages.ClientHello.parseFrom(
            payload.copyOfRange(CaptureMessage.IDENTITY_MAGIC.size, payload.size)
        )
        assertEquals("phone-uuid", hello.clientId)
        assertEquals("MI 9", hello.name)
        assertEquals("MI 9", hello.model)
        assertEquals("usb", hello.transportHint)
        assertEquals(CaptureMessage.IDENTITY_PROTOCOL_VERSION, hello.protocolVersion)
    }

    @Test
    fun `identity reject is magic prefixed and parses`() {
        val reject = Messages.CaptureReject.newBuilder()
            .setReason(Messages.RejectReason.NOT_TARGET)
            .build()
        val payload = CaptureMessage.IDENTITY_MAGIC + reject.toByteArray()

        assertEquals(Messages.RejectReason.NOT_TARGET_VALUE, parseIdentityReject(payload))
    }

    @Test
    fun `audio-like payload is not an identity frame`() {
        val audio = Messages.AudioPacketMessage.newBuilder()
            .setSampleRate(48000)
            .setAudioFormat(2)
            .setChannelCount(1)
            .build()
            .toByteArray()

        assertFalse(hasIdentityMagic(audio))
        assertNull(parseIdentityReject(audio))
    }

    @Test
    fun `malformed identity body parses to null`() {
        val payload = CaptureMessage.IDENTITY_MAGIC + byteArrayOf(0x0A, 0x7F)

        assertNull(parseIdentityReject(payload))
    }
}
