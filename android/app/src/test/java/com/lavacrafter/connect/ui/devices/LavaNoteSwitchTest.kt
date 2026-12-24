// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.ui.devices

import com.lavacrafter.connect.sync.PEER
import com.lavacrafter.connect.sync.device
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class LavaNoteSwitchTest {
    @Test fun showsOnlyWhenItCanDoSomethingOrIsOn() {
        val supported = device(PEER, supported = true)
        assertTrue(showsLavaNoteSync(supported, lavaNoteAvailable = true))
        assertFalse(showsLavaNoteSync(supported, lavaNoteAvailable = false))
        assertFalse(showsLavaNoteSync(device(PEER), lavaNoteAvailable = true))
        assertTrue(showsLavaNoteSync(device(PEER, allowed = true), lavaNoteAvailable = false))
    }
}
