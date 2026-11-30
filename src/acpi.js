// http://www.uefi.org/sites/default/files/resources/ACPI_6_1.pdf

import { v86 } from "./main.js";
import { LOG_ACPI } from "../src/const.js";
import { h } from "./lib.js";
import { dbg_log, dbg_assert } from "./log.js";

// For Types Only
import { CPU } from "./cpu.js";

const PMTIMER_FREQ_SECONDS = 3579545;

/**
 * @constructor
 * @param {CPU} cpu
 */
export function ACPI(cpu)
{
    /** @type {CPU} */
    this.cpu = cpu;

    var io = cpu.io;

    var acpi = {
        pci_id: 0x07 << 3,
        pci_space: [
            0x86, 0x80, 0x13, 0x71, 0x07, 0x00, 0x80, 0x02, 0x08, 0x00, 0x80, 0x06, 0x00, 0x00, 0x80, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x01, 0x00, 0x00,
        ],
        pci_bars: [],
        name: "acpi",
    };

    // 00:07.0 Bridge: Intel Corporation 82371AB/EB/MB PIIX4 ACPI (rev 08)
    cpu.devices.pci.register_device(acpi);

    this.timer_last_value = 0;
    this.timer_imprecision_offset = 0;

    this.status = 1;
    this.pm1_status = 0;
    this.pm1_enable = 0;
    this.last_timer = this.get_timer(v86.microtick());

    this.gpe = new Uint8Array(4);

    io.register_read(0xB000, this, undefined, function()
    {
        dbg_log("ACPI pm1_status read", LOG_ACPI);
        return this.pm1_status;
    });
    io.register_write(0xB000, this, undefined, function(value)
    {
        dbg_log("ACPI pm1_status write: " + h(value, 4), LOG_ACPI);
        this.pm1_status &= ~value;
    });

    io.register_read(0xB002, this, undefined, function()
    {
        dbg_log("ACPI pm1_enable read", LOG_ACPI);
        return this.pm1_enable;
    });
    io.register_write(0xB002, this, undefined, function(value)
    {
        dbg_log("ACPI pm1_enable write: " + h(value), LOG_ACPI);
        this.pm1_enable = value;
    });

    // ACPI status
    io.register_read(0xB004, this, function()
    {
        dbg_log("ACPI status read8", LOG_ACPI);
        return this.status & 0xFF;
    }, function()
    {
        dbg_log("ACPI status read", LOG_ACPI);
        return this.status;
    });
    io.register_write(0xB004, this, undefined, function(value)
    {
        dbg_log("ACPI status write: " + h(value), LOG_ACPI);
        this.status = value;

        // SLP_EN: the guest enters the sleep state SLP_TYP. The only one in the DSDT is S5
        // (soft-off)
        if(value & 1 << 13)
        {
            dbg_log("ACPI power off request: SLP_TYP=" + (value >> 10 & 7), LOG_ACPI);
            this.cpu.bus.send("acpi-power-off");
        }
    });

    // ACPI, pmtimer
    io.register_read(0xB008, this, undefined, undefined, function()
    {
        // SeaBIOS reads this timer all through POST; look for its tables now and then
        if(!this.dsdt_patched && (++this.dsdt_patch_countdown & 0x3FF) === 0)
        {
            this.dsdt_patched = this.patch_dsdt_s5();
        }
        var value = this.get_timer(v86.microtick()) & 0xFFFFFF;
        return value;
    });

    // ACPI, gpe
    io.register_read(0xAFE0, this, function()
    {
        dbg_log("Read gpe#0", LOG_ACPI);
        return this.gpe[0];
    });
    io.register_read(0xAFE1, this, function()
    {
        dbg_log("Read gpe#1", LOG_ACPI);
        return this.gpe[1];
    });
    io.register_read(0xAFE2, this, function()
    {
        dbg_log("Read gpe#2", LOG_ACPI);
        return this.gpe[2];
    });
    io.register_read(0xAFE3, this, function()
    {
        dbg_log("Read gpe#3", LOG_ACPI);
        return this.gpe[3];
    });

    io.register_write(0xAFE0, this, function(value)
    {
        dbg_log("Write gpe#0: " + h(value), LOG_ACPI);
        this.gpe[0] = value;
    });
    io.register_write(0xAFE1, this, function(value)
    {
        dbg_log("Write gpe#1: " + h(value), LOG_ACPI);
        this.gpe[1] = value;
    });
    io.register_write(0xAFE2, this, function(value)
    {
        dbg_log("Write gpe#2: " + h(value), LOG_ACPI);
        this.gpe[2] = value;
    });
    io.register_write(0xAFE3, this, function(value)
    {
        dbg_log("Write gpe#3: " + h(value), LOG_ACPI);
        this.gpe[3] = value;
    });

    // SMI Command Port (0xB2) — handles ACPI enable/disable requests.
    // SeaBIOS FADT: SMI_CMD=0xB2, ACPI_ENABLE=0xF1, ACPI_DISABLE=0xF0
    io.register_write(0xB2, this, function(value)
    {
        dbg_log("ACPI SMI_CMD write: " + h(value), LOG_ACPI);
        if(value === 0xF1)
        {
            // ACPI_ENABLE: set SCI_EN (bit 0) in PM1a_CNT
            this.status |= 1;
            dbg_log("ACPI enabled (SCI_EN set)", LOG_ACPI);
        }
        else if(value === 0xF0)
        {
            // ACPI_DISABLE: clear SCI_EN
            this.status &= ~1;
            dbg_log("ACPI disabled (SCI_EN cleared)", LOG_ACPI);
        }
    });

    this.dsdt_patched = false;
    this.dsdt_patch_countdown = 0;
}

ACPI.prototype.timer = function(now)
{
    var timer = this.get_timer(now);
    var highest_bit_changed = ((timer ^ this.last_timer) & (1 << 23)) !== 0;

    if((this.pm1_enable & 1) && highest_bit_changed)
    {
        dbg_log("ACPI raise irq", LOG_ACPI);
        this.pm1_status |= 1;
        this.cpu.device_raise_irq(9);
    }
    else
    {
        this.cpu.device_lower_irq(9);
    }

    this.last_timer = timer;
    return 100; // TODO
};

ACPI.prototype.get_timer = function(now)
{
    const t = Math.round(now * (PMTIMER_FREQ_SECONDS / 1000));

    // Due to the low precision of JavaScript's time functions we increment the
    // returned timer value every time it is read

    if(t === this.timer_last_value)
    {
        // don't go past 1ms

        if(this.timer_imprecision_offset < PMTIMER_FREQ_SECONDS / 1000)
        {
            this.timer_imprecision_offset++;
        }
    }
    else
    {
        dbg_assert(t > this.timer_last_value);

        const previous_timer = this.timer_last_value + this.timer_imprecision_offset;

        // don't go back in time

        if(previous_timer <= t)
        {
            this.timer_imprecision_offset = 0;
            this.timer_last_value = t;
        }
        else
        {
            dbg_log("Warning: Overshot pmtimer, waiting;" +
                    " current=" + t +
                    " last=" + this.timer_last_value +
                    " offset=" + this.timer_imprecision_offset, LOG_ACPI);
        }
    }

    return this.timer_last_value + this.timer_imprecision_offset;
};

/**
 * Append a \_S5_ object to the DSDT that SeaBIOS built, so that a guest finds the sleep type
 * for soft-off. Returns false until the tables exist.
 *
 * RSDP (0xE0000-0xFFFFF, "RSD PTR ") +16 -> RSDT, its entries from +36 -> FACP +40 -> DSDT.
 */
ACPI.prototype.patch_dsdt_s5 = function()
{
    const cpu = this.cpu;
    const signature_at = (addr, signature) =>
        Array.from(signature).every((c, i) => cpu.read8(addr + i) === c.charCodeAt(0));

    let rsdp = 0xE0000;
    while(rsdp < 0x100000 && !signature_at(rsdp, "RSD PTR "))
    {
        rsdp += 16;
    }
    if(rsdp === 0x100000)
    {
        return false;
    }

    const rsdt = cpu.read32s(rsdp + 16) >>> 0;
    if(!signature_at(rsdt, "RSDT"))
    {
        return false;
    }

    const rsdt_length = cpu.read32s(rsdt + 4) >>> 0;
    let dsdt = 0;
    for(let entry = rsdt + 36; entry < rsdt + rsdt_length; entry += 4)
    {
        const table = cpu.read32s(entry) >>> 0;
        if(signature_at(table, "FACP"))
        {
            dsdt = cpu.read32s(table + 40) >>> 0;
        }
    }
    if(!dsdt || !signature_at(dsdt, "DSDT"))
    {
        return false;
    }

    const length = cpu.read32s(dsdt + 4) >>> 0;
    const table = cpu.read_blob(dsdt, length);
    const s5_name = [0x5F, 0x53, 0x35, 0x5F]; // _S5_

    if(table.some((_, i) => i >= 36 && s5_name.every((byte, j) => table[i + j] === byte)))
    {
        return true;
    }

    const patched = new Uint8Array(length + 16);
    patched.set(table);
    patched.set([
        0x08, ...s5_name,       // NameOp _S5_
        0x12, 0x0A, 0x04,       // PackageOp, PkgLength, 4 elements
        0x0A, 0x05, 0x0A, 0x05, // SLP_TYPa, SLP_TYPb: 5
        0x0A, 0x05, 0x0A, 0x05, // reserved
    ], length);
    new DataView(patched.buffer).setUint32(4, patched.length, true);
    patched[9] = 0;
    patched[9] = -patched.reduce((sum, byte) => sum + byte, 0) & 0xFF;

    cpu.write_blob(patched, dsdt);
    dbg_log("ACPI: added \\_S5_ to the DSDT at " + h(dsdt), LOG_ACPI);
    return true;
};

ACPI.prototype.get_state = function()
{
    var state = [];
    state[0] = this.status;
    state[1] = this.pm1_status;
    state[2] = this.pm1_enable;
    state[3] = this.gpe;
    return state;
};

ACPI.prototype.set_state = function(state)
{
    this.status = state[0];
    this.pm1_status = state[1];
    this.pm1_enable = state[2];
    this.gpe = state[3];
};
