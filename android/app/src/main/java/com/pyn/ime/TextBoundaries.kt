package com.pyn.ime

import android.icu.text.BreakIterator

/** Where Backspace stops: whole grapheme clusters (emoji, combining marks, flags) or whole words. */
object TextBoundaries {

    /** UTF-16 length of the last user-perceived character of [text] (0 when empty). */
    fun lastGraphemeLength(text: CharSequence): Int {
        if (text.isEmpty()) return 0
        val s = text.toString()
        val it = BreakIterator.getCharacterInstance()
        it.setText(s)
        val start = it.preceding(s.length)
        return if (start == BreakIterator.DONE || start < 0 || start >= s.length) {
            Character.charCount(s.codePointBefore(s.length))
        } else {
            s.length - start
        }
    }

    /** UTF-16 length of one word step: trailing spaces plus the word (or symbol) before them. */
    fun lastWordLength(text: CharSequence): Int {
        if (text.isEmpty()) return 0
        val s = text.toString()
        var end = s.length
        while (end > 0 && Character.isWhitespace(s[end - 1])) end--
        if (end == 0) return s.length
        val it = BreakIterator.getWordInstance()
        it.setText(s)
        var start = it.preceding(end)
        if (start == BreakIterator.DONE || start < 0) start = 0
        return s.length - start
    }
}
