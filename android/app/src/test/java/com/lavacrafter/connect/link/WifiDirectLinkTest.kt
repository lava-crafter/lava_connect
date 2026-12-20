// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.link

import org.junit.Assert.assertEquals
import org.junit.Test

class WifiDirectLinkTest {
    @Test
    fun aGroupFollowsTheStationChannelOrLetsAndroidChoose() {
        assertEquals(5180, WifiDirectLink.groupFrequency(5180))
        assertEquals(2437, WifiDirectLink.groupFrequency(2437))
        // WifiInfo reports -1 when the station is not connected.
        assertEquals(0, WifiDirectLink.groupFrequency(-1))
        assertEquals(0, WifiDirectLink.groupFrequency(0))
    }

    @Test
    fun permissionsDependOnTheAndroidVersion() {
        val location = listOf("android.permission.ACCESS_FINE_LOCATION", "android.permission.ACCESS_COARSE_LOCATION")
        assertEquals(location, WifiDirectLink.permissions(29))
        assertEquals(location, WifiDirectLink.permissions(32))
        assertEquals(listOf("android.permission.NEARBY_WIFI_DEVICES"), WifiDirectLink.permissions(33))
    }
}
