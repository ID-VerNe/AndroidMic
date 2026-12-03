package io.github.teamclouday.androidMic.domain.service

// definition of an audio packet
data class AudioPacket(
    val buffer: ByteArray,
    val sampleRate: Int,
    val channelCount: Int,
    val audioFormat: Int,
    /** 采集侧单调时钟时间戳（纳秒），用于多路混音的时间轴对齐；旧路径忽略。 */
    val captureTsNs: Long = 0L,
)