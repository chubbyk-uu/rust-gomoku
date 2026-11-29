package io.github.chubbykuu.rustgomoku

import android.content.Context
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.media.MediaPlayer
import android.media.SoundPool
import android.util.Log
import java.io.IOException

/** Activity-scoped audio. All calls and callbacks run on the main thread. */
internal class GameAudio(private val context: Context) {
    private val audioManager = context.getSystemService(AudioManager::class.java)
    private var foreground = false
    private var musicEnabled = false

    private val sounds = SoundPool.Builder()
        .setMaxStreams(2)
        .setAudioAttributes(gameAttributes(AudioAttributes.CONTENT_TYPE_SONIFICATION))
        .build()
    private val stoneId: Int
    private var stoneReady = false
    private var pendingStone = false

    init {
        sounds.setOnLoadCompleteListener { _, _, status ->
            stoneReady = status == 0
            if (pendingStone && stoneReady) playStone()
            pendingStone = false
        }
        stoneId = sounds.load(context, R.raw.stone, 1)
    }

    private val musicAttributes = gameAttributes(AudioAttributes.CONTENT_TYPE_MUSIC)
    private var music: MediaPlayer? = null
    private var musicReady = false
    private var focus = AudioManager.AUDIOFOCUS_REQUEST_FAILED
    private val focusRequest = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
        .setAudioAttributes(musicAttributes)
        .setAcceptsDelayedFocusGain(true)
        .setWillPauseWhenDucked(true)
        .setOnAudioFocusChangeListener { change ->
            if (focus != AudioManager.AUDIOFOCUS_REQUEST_FAILED) {
                focus = when (change) {
                    AudioManager.AUDIOFOCUS_GAIN -> AudioManager.AUDIOFOCUS_REQUEST_GRANTED
                    AudioManager.AUDIOFOCUS_LOSS -> AudioManager.AUDIOFOCUS_REQUEST_FAILED
                    else -> AudioManager.AUDIOFOCUS_REQUEST_DELAYED
                }
                updatePlayback()
            }
        }
        .build()

    fun resume() {
        foreground = true
        updateMusic()
    }

    fun pause() {
        foreground = false
        pendingStone = false
        updateMusic()
    }

    fun release() {
        pause()
        music?.release()
        music = null
        musicReady = false
        sounds.release()
    }

    fun playStone() {
        if (!foreground) return
        if (stoneReady) {
            sounds.play(stoneId, 1f, 1f, 1, 0, 1f)
        } else {
            pendingStone = true
        }
    }

    fun setBackgroundMusic(enabled: Boolean) {
        musicEnabled = enabled
        updateMusic()
    }

    private fun updateMusic() {
        if (!foreground || !musicEnabled) {
            if (focus != AudioManager.AUDIOFOCUS_REQUEST_FAILED) {
                focus = AudioManager.AUDIOFOCUS_REQUEST_FAILED
                audioManager.abandonAudioFocusRequest(focusRequest)
            }
        } else if (music == null) {
            loadMusic()
        } else if (musicReady && focus == AudioManager.AUDIOFOCUS_REQUEST_FAILED) {
            focus = audioManager.requestAudioFocus(focusRequest)
        }
        updatePlayback()
    }

    private fun updatePlayback() {
        val player = music ?: return
        if (!musicReady) return
        val shouldPlay = foreground && musicEnabled && focus == AudioManager.AUDIOFOCUS_REQUEST_GRANTED
        if (shouldPlay && !player.isPlaying) player.start()
        if (!shouldPlay && player.isPlaying) player.pause()
    }

    private fun loadMusic() {
        val player = MediaPlayer()
        music = player
        player.setAudioAttributes(musicAttributes)
        player.setOnPreparedListener {
            if (music === it) {
                it.isLooping = true
                it.setVolume(MUSIC_VOLUME, MUSIC_VOLUME)
                musicReady = true
                updateMusic()
            }
        }
        player.setOnErrorListener { failed, what, extra ->
            if (music === failed) {
                music = null
                musicReady = false
                focus = AudioManager.AUDIOFOCUS_REQUEST_FAILED
                audioManager.abandonAudioFocusRequest(focusRequest)
                failed.release()
            }
            Log.w("GomokuAudio", "Background music error: $what/$extra")
            true
        }
        try {
            context.assets.openFd("audio/warm-memories.ogg").use { track ->
                player.setDataSource(track.fileDescriptor, track.startOffset, track.length)
            }
            player.prepareAsync()
        } catch (error: IOException) {
            music = null
            player.release()
            Log.w("GomokuAudio", "Could not load the background track", error)
        }
    }

    companion object {
        private const val MUSIC_VOLUME = 0.25f

        private fun gameAttributes(contentType: Int): AudioAttributes =
            AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_GAME)
                .setContentType(contentType)
                .build()
    }
}
