// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.ui.devices

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.filled.Image
import androidx.compose.material.icons.filled.LinkOff
import androidx.compose.material.icons.filled.Monitor
import androidx.compose.material.icons.filled.Sync
import androidx.compose.material.icons.filled.TextFields
import androidx.compose.material.icons.filled.WifiTethering
import androidx.compose.material.icons.filled.WifiTetheringOff
import androidx.compose.material.icons.filled.Workspaces
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.LifecycleResumeEffect
import com.lavacrafter.connect.DeviceInfo
import com.lavacrafter.connect.R
import com.lavacrafter.connect.ui.common.CopyableId
import com.lavacrafter.connect.ui.common.SettingsGroup
import com.lavacrafter.connect.ui.common.SettingsSwitchItem
import com.lavacrafter.connect.ui.common.StatusChip
import com.lavacrafter.connect.ui.common.deviceStateLabel
import com.lavacrafter.connect.ui.common.platformIcon
import com.lavacrafter.connect.ui.design.LavaSpacing
import com.lavacrafter.connect.ui.design.component.LavaCard
import com.lavacrafter.connect.ui.design.component.LavaDialog
import com.lavacrafter.connect.ui.design.component.LavaIconButton
import com.lavacrafter.connect.ui.design.component.LavaTooltip

@Composable
internal fun DeviceDetail(
    device: DeviceInfo,
    activeGroupName: String?,
    showBack: Boolean,
    onBack: () -> Unit,
    onPair: () -> Unit,
    onComparePairing: () -> Unit,
    onCancelPair: () -> Unit,
    onUnpair: () -> Unit,
    onCapability: (Int, Boolean) -> Unit,
    onGroupMember: (Boolean) -> Unit,
    onCopy: (String) -> Unit,
    onStartDisplay: () -> Unit = {},
    /** Turn the Wi-Fi Direct permission for this device on or off. */
    onDirect: (Boolean) -> Unit = {},
    /** Start (true) or end (false) a Wi-Fi Direct link now. */
    onLink: (Boolean) -> Unit = {},
    /** Use Wi-Fi Direct for the second screen without measuring the LAN first. */
    onPreferDirect: (Boolean) -> Unit = {},
    lavaNoteAvailable: Boolean = false,
    /** Look whether Lava Note can sync; the answer arrives as [lavaNoteAvailable]. */
    onCheckLavaNote: () -> Unit = {},
) {
    // Again on return to the app: the user may have installed or first opened Lava Note meanwhile.
    LifecycleResumeEffect(device.id, device.trusted, device.dataSyncSupported) {
        if (device.trusted) onCheckLavaNote()
        onPauseOrDispose {}
    }
    var confirmUnpair by rememberSaveable(device.id) { mutableStateOf(false) }
    Column(
        Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(bottom = 96.dp),
    ) {
        Row(
            Modifier.fillMaxWidth().padding(horizontal = LavaSpacing.small, vertical = LavaSpacing.medium),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            if (showBack) {
                val back = stringResource(R.string.device_back)
                LavaTooltip(text = back) {
                    LavaIconButton(onClick = onBack, contentDescription = back) {
                        Icon(Icons.AutoMirrored.Filled.ArrowBack, contentDescription = null)
                    }
                }
            } else {
                Spacer(Modifier.size(LavaSpacing.small))
            }
            Icon(platformIcon(device.platform), contentDescription = null, tint = MaterialTheme.colorScheme.primary)
            Spacer(Modifier.size(LavaSpacing.medium))
            Column(Modifier.weight(1f)) {
                Text(device.name, style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.SemiBold)
                Row(horizontalArrangement = Arrangement.spacedBy(LavaSpacing.extraSmall)) {
                    StatusChip(deviceStateLabel(device.state), active = device.state == "connected")
                    StatusChip(device.platform, active = false)
                }
            }
        }
        Column(Modifier.widthIn(max = 760.dp).padding(horizontal = LavaSpacing.large)) {
            CopyableId(
                label = stringResource(R.string.device_fingerprint),
                value = device.id,
                copyLabel = stringResource(R.string.device_copy_id),
                onCopy = onCopy,
            )
            Spacer(Modifier.size(LavaSpacing.large))
            when {
                device.state == "pairing" && device.pairingCode != null -> {
                    LavaCard(Modifier.fillMaxWidth()) {
                        Text(stringResource(R.string.pairing_code), style = MaterialTheme.typography.labelLarge)
                        Text(
                            device.pairingCode,
                            style = MaterialTheme.typography.displaySmall,
                            color = MaterialTheme.colorScheme.primary,
                        )
                        Text(stringResource(R.string.pairing_message), style = MaterialTheme.typography.bodyMedium)
                        Spacer(Modifier.size(LavaSpacing.medium))
                        Row(horizontalArrangement = Arrangement.spacedBy(LavaSpacing.small)) {
                            Button(onClick = onComparePairing, shape = MaterialTheme.shapes.small) {
                                Text(stringResource(R.string.device_confirm_pairing))
                            }
                            OutlinedButton(onClick = onCancelPair, shape = MaterialTheme.shapes.small) {
                                Text(stringResource(R.string.common_cancel))
                            }
                        }
                    }
                }

                !device.trusted -> {
                    LavaCard(Modifier.fillMaxWidth()) {
                        Text(stringResource(R.string.device_not_trusted), style = MaterialTheme.typography.bodyMedium)
                        if (device.state == "available") {
                            Spacer(Modifier.size(LavaSpacing.medium))
                            Button(onClick = onPair, shape = MaterialTheme.shapes.small) { Text(stringResource(R.string.device_pair)) }
                        }
                    }
                }
            }
        }
        if (device.trusted) {
            SettingsGroup(activeGroupName ?: stringResource(R.string.groups_default)) {
                SettingsSwitchItem(
                    title = stringResource(R.string.device_sync_in_group),
                    description =
                        stringResource(if (device.groupCompatible) R.string.device_group_ready else R.string.device_group_not_ready),
                    icon = Icons.Filled.Workspaces,
                    checked = device.syncInGroup,
                    onCheckedChange = onGroupMember,
                )
                SettingsSwitchItem(
                    title = stringResource(R.string.device_text),
                    description = stringResource(R.string.device_text_description),
                    icon = Icons.Filled.TextFields,
                    checked = device.text,
                    onCheckedChange = { onCapability(1, it) },
                )
                SettingsSwitchItem(
                    title = stringResource(R.string.device_image),
                    description = stringResource(R.string.device_image_description),
                    icon = Icons.Filled.Image,
                    checked = device.image,
                    onCheckedChange = { onCapability(2, it) },
                )
                if (device.displaySupported || device.displayEnabled) {
                    SettingsSwitchItem(
                        title = stringResource(R.string.device_display),
                        description = stringResource(R.string.device_display_description),
                        icon = Icons.Filled.Monitor,
                        checked = device.displayEnabled,
                        // 4 = DISPLAY_SINK: this device shows the peer's virtual display.
                        onCheckedChange = { onCapability(4, it) },
                    )
                }
                if (device.directSupported || device.directEnabled) {
                    SettingsSwitchItem(
                        title = stringResource(R.string.device_direct),
                        description = directDescription(device),
                        icon = Icons.Filled.WifiTethering,
                        checked = device.directEnabled,
                        onCheckedChange = onDirect,
                    )
                }
                if (device.directEnabled) {
                    SettingsSwitchItem(
                        title = stringResource(R.string.device_direct_prefer),
                        description = stringResource(R.string.device_direct_prefer_description),
                        icon = null,
                        checked = device.preferDirect,
                        onCheckedChange = onPreferDirect,
                    )
                }
                if (showsLavaNoteSync(device, lavaNoteAvailable)) {
                    SettingsSwitchItem(
                        title = stringResource(R.string.device_lava_note),
                        description =
                            stringResource(
                                if (device.dataSyncEnabled && !device.dataSyncReady && device.state == "connected") {
                                    R.string.device_lava_note_not_ready
                                } else {
                                    R.string.device_lava_note_description
                                },
                            ),
                        icon = Icons.Filled.Sync,
                        checked = device.dataSyncEnabled,
                        // 8 = DATA_SYNC
                        onCheckedChange = { onCapability(8, it) },
                    )
                }
            }
            linkReasonText(device)?.let { reason ->
                Text(
                    reason,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(horizontal = LavaSpacing.large),
                )
            }
            if (device.directReady) {
                val linked = device.directState != "idle"
                OutlinedButton(
                    onClick = { onLink(!linked) },
                    shape = MaterialTheme.shapes.small,
                    modifier = Modifier.padding(horizontal = LavaSpacing.large, vertical = LavaSpacing.small),
                ) {
                    Icon(
                        if (linked) Icons.Filled.WifiTetheringOff else Icons.Filled.WifiTethering,
                        contentDescription = null,
                        modifier = Modifier.size(18.dp),
                    )
                    Spacer(Modifier.size(LavaSpacing.small))
                    Text(stringResource(if (linked) R.string.device_direct_stop else R.string.device_direct_start))
                }
            }
            if (device.displaySupported && device.displayEnabled) {
                Column(Modifier.padding(horizontal = LavaSpacing.large)) {
                    Button(
                        onClick = onStartDisplay,
                        enabled = device.displayReady,
                        shape = MaterialTheme.shapes.small,
                    ) {
                        Icon(Icons.Filled.Monitor, contentDescription = null, modifier = Modifier.size(18.dp))
                        Spacer(Modifier.size(LavaSpacing.small))
                        Text(stringResource(R.string.device_display_connect))
                    }
                    if (!device.displayReady) {
                        Text(
                            stringResource(R.string.device_display_not_ready),
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            }
            OutlinedButton(
                onClick = { confirmUnpair = true },
                shape = MaterialTheme.shapes.small,
                colors = ButtonDefaults.outlinedButtonColors(contentColor = MaterialTheme.colorScheme.error),
                modifier = Modifier.padding(LavaSpacing.large),
            ) {
                Icon(Icons.Filled.LinkOff, contentDescription = null, modifier = Modifier.size(18.dp))
                Spacer(Modifier.size(LavaSpacing.small))
                Text(stringResource(R.string.device_unpair))
            }
        }
    }
    if (confirmUnpair) {
        LavaDialog(
            title = stringResource(R.string.device_unpair_title, device.name),
            text = stringResource(R.string.device_unpair_message),
            confirmLabel = stringResource(R.string.device_unpair),
            destructive = true,
            onDismissRequest = { confirmUnpair = false },
            onConfirm = {
                confirmUnpair = false
                onUnpair()
            },
        )
    }
}

/** Once allowed it can always be withdrawn; otherwise both ends must have something to sync. */
internal fun showsLavaNoteSync(
    device: DeviceInfo,
    lavaNoteAvailable: Boolean,
): Boolean = device.dataSyncEnabled || (device.dataSyncSupported && lavaNoteAvailable)

@Composable
private fun directDescription(device: DeviceInfo): String =
    when {
        device.directState == "up" && device.directFrequencyMhz > 0 -> {
            stringResource(R.string.device_direct_up_frequency, device.directFrequencyMhz)
        }

        device.directState == "up" -> {
            stringResource(R.string.device_direct_up)
        }

        device.directState == "standby" -> {
            stringResource(R.string.device_direct_standby)
        }

        device.directState == "connecting" -> {
            stringResource(R.string.device_direct_connecting)
        }

        device.directEnabled && !device.directReady && device.state == "connected" -> {
            stringResource(R.string.device_direct_not_ready)
        }

        else -> {
            stringResource(R.string.device_direct_description)
        }
    }

/** "12.3 Mbit/s" from kbit/s. */
internal fun rate(kbps: Int): String = String.format(java.util.Locale.ROOT, "%.1f Mbit/s", kbps / 1000.0)

/** Why the connection uses the path it does, after the core chose one (docs/link-selection.md). */
@Composable
private fun linkReasonText(device: DeviceInfo): String? =
    when (device.linkReason) {
        "lan_sufficient" -> stringResource(R.string.link_reason_lan_sufficient, rate(device.lanKbps))
        "lan_slow" -> stringResource(R.string.link_reason_lan_slow, rate(device.lanKbps), rate(device.directKbps))
        "direct_not_faster" -> stringResource(R.string.link_reason_direct_not_faster)
        "direct_unreachable" -> stringResource(R.string.link_reason_direct_unreachable)
        "direct_slow" -> stringResource(R.string.link_reason_direct_slow)
        "remembered" -> stringResource(R.string.link_reason_remembered)
        "preferred" -> stringResource(R.string.link_reason_preferred)
        "timed_out" -> stringResource(R.string.link_reason_timed_out)
        else -> null
    }.takeIf { device.state == "connected" }
