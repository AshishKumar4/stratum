// AHCI host bus adapter (ICH9) with SATA disks.
// Serial ATA AHCI 1.3.1: https://www.intel.com/content/dam/www/public/us/en/documents/technical-specifications/serial-ata-ahci-spec-rev1-3-1.pdf

import { LOG_DISK } from "./const.js";
import { h } from "./lib.js";
import { dbg_assert, dbg_log } from "./log.js";

// For Types Only
import { CPU } from "./cpu.js";

const AHCI_MEM_ADDRESS = 0xFEA00000;
const AHCI_MEM_SIZE = 0x20000;

const PORT_COUNT = 4;
const SLOT_COUNT = 32;
const SECTOR_SIZE = 512;
// Data moves between a disk and guest memory in pieces of this size
const TRANSFER_PIECE_SIZE = 0x100000;

// HBA registers
const HBA_CAP = 0x00;
const HBA_GHC = 0x04;
const HBA_IS = 0x08;
const HBA_PI = 0x0C;
const HBA_VS = 0x10;
const HBA_CAP2 = 0x24;
const HBA_PORTS = 0x100;
const HBA_PORT_SIZE = 0x80;

// 32 command slots, AHCI only, 3 Gbps
const CAP = PORT_COUNT - 1 | SLOT_COUNT - 1 << 8 | 1 << 18 | 2 << 20;
const VERSION_1_3 = 0x00010300;

const GHC_HR = 1 << 0;
const GHC_IE = 1 << 1;
const GHC_AE = 1 << 31;

// Port registers
const PORT_CLB = 0x00;
const PORT_FB = 0x08;
const PORT_IS = 0x10;
const PORT_IE = 0x14;
const PORT_CMD = 0x18;
const PORT_TFD = 0x20;
const PORT_SIG = 0x24;
const PORT_SSTS = 0x28;
const PORT_SCTL = 0x2C;
const PORT_SERR = 0x30;
const PORT_SACT = 0x34;
const PORT_CI = 0x38;

const CMD_ST = 1 << 0;
const CMD_SUD = 1 << 1;
const CMD_POD = 1 << 2;
const CMD_FRE = 1 << 4;
const CMD_FR = 1 << 14;
const CMD_CR = 1 << 15;
const CMD_WRITABLE = CMD_ST | CMD_SUD | CMD_POD | CMD_FRE;

const IS_DHRS = 1 << 0;
const IS_PSS = 1 << 1;
const IS_TFES = 1 << 30;

const SIG_ATA = 0x00000101;
// Device present, 3 Gbps, interface active
const SSTS_PRESENT = 0x123;

const ATA_SR_DRDY = 0x40;
const ATA_SR_DSC = 0x10;
const ATA_SR_ERR = 0x01;
const ATA_ER_ABRT = 0x04;
const ATA_ER_IDNF = 0x10;

const FIS_TYPE_REG_H2D = 0x27;
const FIS_TYPE_REG_D2H = 0x34;
const FIS_TYPE_PIO_SETUP = 0x5F;

// Offsets in the received FIS area
const RFIS_PIO_SETUP = 0x20;
const RFIS_D2H = 0x40;

const ATA_CMD_READ_DMA = 0xC8;
const ATA_CMD_READ_DMA_EXT = 0x25;
const ATA_CMD_WRITE_DMA = 0xCA;
const ATA_CMD_WRITE_DMA_EXT = 0x35;
// The PIO commands move their data through the same memory regions as the DMA commands
const ATA_CMD_READ_SECTORS = 0x20;
const ATA_CMD_READ_SECTORS_EXT = 0x24;
const ATA_CMD_WRITE_SECTORS = 0x30;
const ATA_CMD_WRITE_SECTORS_EXT = 0x34;
const ATA_CMD_FLUSH_CACHE = 0xE7;
const ATA_CMD_FLUSH_CACHE_EXT = 0xEA;
const ATA_CMD_IDENTIFY = 0xEC;
const ATA_CMD_SET_FEATURES = 0xEF;
const ATA_CMD_READ_VERIFY = 0x40;
const ATA_CMD_READ_VERIFY_EXT = 0x42;
const ATA_CMD_STANDBY_IMMEDIATE = 0xE0;
const ATA_CMD_IDLE_IMMEDIATE = 0xE1;
const ATA_CMD_CHECK_POWER_MODE = 0xE5;
const ATA_CMD_INIT_DEVICE_PARAMETERS = 0x91;
const ATA_CMD_RECALIBRATE = 0x10;

/**
 * @constructor
 * @param {CPU} cpu
 * @param {Array<{ byteLength: number, get: function(number, number, function(Uint8Array)),
 *                 set: function(number, Uint8Array, function()) }|undefined>} disks
 *        One disk per port
 */
export function AHCIController(cpu, disks)
{
    /** @const @type {CPU} */
    this.cpu = cpu;
    this.name = "ahci";

    dbg_assert(disks.length <= PORT_COUNT);

    this.ghc = GHC_AE;
    this.interrupt_status = 0;
    this.ports = [];
    for(let i = 0; i < PORT_COUNT; i++)
    {
        this.ports.push(new AHCIPort(this, i, disks[i]));
    }

    this.pci_id = 0x1F << 3;
    this.pci_space = [
        // 8086:2922, memory space and bus master enabled
        0x86, 0x80, 0x22, 0x29, 0x06, 0x00, 0x00, 0x00,
        // revision, AHCI 1.0 programming interface, SATA, mass storage
        0x02, 0x01, 0x06, 0x01, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // BAR5: the HBA registers
        0x00, 0x00, 0x00, 0x00,
        AHCI_MEM_ADDRESS & 0xFF, AHCI_MEM_ADDRESS >> 8 & 0xFF, AHCI_MEM_ADDRESS >> 16 & 0xFF, AHCI_MEM_ADDRESS >>> 24,
        0x00, 0x00, 0x00, 0x00, 0x86, 0x80, 0x22, 0x29,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
    ];
    this.pci_bars = [undefined, undefined, undefined, undefined, undefined, { size: AHCI_MEM_SIZE }];

    // The handlers get the address as a signed number
    const offset = addr => (addr >>> 0) - AHCI_MEM_ADDRESS;

    cpu.io.mmap_register(AHCI_MEM_ADDRESS, AHCI_MEM_SIZE,
        addr => this.read32(offset(addr) & ~3) >>> 8 * (addr & 3) & 0xFF,
        (addr, value) =>
        {
            // Registers are written as double words; a byte write replaces one byte of it
            const shift = 8 * (addr & 3);
            const register = offset(addr) & ~3;
            this.write32(register, this.read32(register) & ~(0xFF << shift) | value << shift);
        },
        addr => this.read32(offset(addr)),
        (addr, value) => this.write32(offset(addr), value),
        // A write to a register of a port can run the commands that wait (a start of the port,
        // a command that is issued) and can send the guest a FIS (a reset of the link): those
        // read their tables in guest memory and copy data
        addr =>
        {
            const port = offset(addr) >= HBA_PORTS && this.ports[offset(addr) - HBA_PORTS >> 7];
            if(!port) return undefined;
            const issues = (offset(addr) & HBA_PORT_SIZE - 1 & ~3) === PORT_CI;
            return (need, value) => port.command_guest_memory(need, issues ? value << 8 * (addr & 3) : 0);
        });

    cpu.devices.pci.register_device(this);
}

/** @param {number} offset Of the register in the memory of the controller */
AHCIController.prototype.read32 = function(offset)
{
    if(offset >= HBA_PORTS)
    {
        const port = this.ports[offset - HBA_PORTS >> 7];
        return port ? port.read(offset & HBA_PORT_SIZE - 1) : 0;
    }

    switch(offset)
    {
        case HBA_CAP: return CAP;
        case HBA_GHC: return this.ghc;
        case HBA_IS: return this.interrupt_status;
        case HBA_PI: return (1 << PORT_COUNT) - 1;
        case HBA_VS: return VERSION_1_3;
        case HBA_CAP2: return 0;
        default:
            dbg_log("ahci: read from unknown register " + h(offset), LOG_DISK);
            return 0;
    }
};

AHCIController.prototype.write32 = function(offset, value)
{
    if(offset >= HBA_PORTS)
    {
        const port = this.ports[offset - HBA_PORTS >> 7];
        port && port.write(offset & HBA_PORT_SIZE - 1, value);
        return;
    }

    switch(offset)
    {
        case HBA_GHC:
            if(value & GHC_HR)
            {
                this.ghc = GHC_AE;
                this.interrupt_status = 0;
                // The addresses of the command list and of the received FIS survive (10.4.3)
                this.ports.forEach(port => port.reset());
            }
            else
            {
                this.ghc = GHC_AE | value & GHC_IE;
            }
            this.update_irq();
            break;
        case HBA_IS:
            this.interrupt_status &= ~value;
            this.update_irq();
            break;
        default:
            dbg_log("ahci: write to read-only or unknown register " + h(offset) + ": " + h(value >>> 0), LOG_DISK);
    }
};

AHCIController.prototype.update_irq = function()
{
    for(const port of this.ports)
    {
        if(port.interrupt_status & port.interrupt_enable)
        {
            this.interrupt_status |= 1 << port.index;
        }
    }

    if(this.interrupt_status && this.ghc & GHC_IE)
    {
        this.cpu.devices.pci.raise_irq(this.pci_id);
    }
    else
    {
        this.cpu.devices.pci.lower_irq(this.pci_id);
    }
};

AHCIController.prototype.get_state = function()
{
    return [this.ghc, this.interrupt_status, this.ports.map(port => port.get_state())];
};

AHCIController.prototype.set_state = function(state)
{
    this.ghc = state[0];
    this.interrupt_status = state[1];
    // The interrupt line is part of the state of the interrupt controllers
    this.ports.forEach((port, i) => port.set_state(state[2][i]));
};

/**
 * @constructor
 */
function AHCIPort(controller, index, disk)
{
    this.controller = controller;
    this.cpu = controller.cpu;
    this.index = index;
    this.disk = disk;
    this.sector_count = disk ? Math.floor(disk.byteLength / SECTOR_SIZE) : 0;

    // A command slot is being worked on. Further slots wait in command_issue
    this.running = false;
    // Counts the times that the commands in work were given up: a disk that answers one of
    // them later must not touch guest memory or the registers
    this.commands_cancelled = 0;

    this.command_list_base = 0;
    this.fis_base = 0;
    this.reset();
}

AHCIPort.prototype.reset = function()
{
    this.cancel_commands();
    this.interrupt_status = 0;
    this.interrupt_enable = 0;
    this.command = CMD_SUD | CMD_POD;
    this.sata_control = 0;
    this.sata_error = 0;
    this.task_file = this.disk ? ATA_SR_DRDY | ATA_SR_DSC : 0x7F;
};

AHCIPort.prototype.read = function(offset)
{
    switch(offset)
    {
        case PORT_CLB: return this.command_list_base;
        case PORT_FB: return this.fis_base;
        case PORT_IS: return this.interrupt_status;
        case PORT_IE: return this.interrupt_enable;
        case PORT_CMD: return this.command;
        case PORT_TFD: return this.task_file;
        case PORT_SIG: return this.disk ? SIG_ATA : -1;
        case PORT_SSTS: return this.disk ? SSTS_PRESENT : 0;
        case PORT_SCTL: return this.sata_control;
        case PORT_SERR: return this.sata_error;
        case PORT_SACT: return this.sata_active;
        case PORT_CI: return this.command_issue;
        // the upper halves of the 64-bit addresses and the unused registers
        default: return 0;
    }
};

AHCIPort.prototype.write = function(offset, value)
{
    switch(offset)
    {
        case PORT_CLB:
            this.command_list_base = value & ~0x3FF;
            break;
        case PORT_FB:
            this.fis_base = value & ~0xFF;
            break;
        case PORT_IS:
            this.interrupt_status &= ~value;
            this.controller.update_irq();
            break;
        case PORT_IE:
            this.interrupt_enable = value;
            this.controller.update_irq();
            break;
        case PORT_CMD:
            if(this.command & CMD_ST && !(value & CMD_ST))
            {
                // The command list stops: a driver reuses it once CR is clear
                this.cancel_commands();
            }
            this.command = value & CMD_WRITABLE |
                (value & CMD_ST ? CMD_CR : 0) | (value & CMD_FRE ? CMD_FR : 0);
            this.run_next_command();
            break;
        case PORT_SCTL:
            // DET = 1 is a reset of the interface, which a device answers with its signature
            if((this.sata_control & 0xF) === 1 && (value & 0xF) === 0 && this.disk)
            {
                this.task_file = ATA_SR_DRDY | ATA_SR_DSC;
                this.send_d2h_fis(ATA_SR_DRDY | ATA_SR_DSC, 0x01);
            }
            this.sata_control = value;
            break;
        case PORT_SERR:
            this.sata_error &= ~value;
            break;
        case PORT_SACT:
            this.sata_active |= value;
            break;
        case PORT_CI:
            this.command_issue |= value;
            this.run_next_command();
            break;
    }
};

AHCIPort.prototype.cancel_commands = function()
{
    this.commands_cancelled++;
    this.running = false;
    this.command_issue = 0;
    this.sata_active = 0;
};

AHCIPort.prototype.run_next_command = function()
{
    if(this.running || !(this.command & CMD_ST) || !this.command_issue)
    {
        return;
    }

    const slot = Math.clz32(this.command_issue & -this.command_issue) ^ 31;
    const header_addr = this.command_list_base + slot * 32;
    const header = this.cpu.read32s(header_addr);
    const table_addr = this.cpu.read32s(header_addr + 8);
    const fis = this.cpu.read_blob(table_addr, 20);
    const prdt_length = header >>> 16;

    // Slot number in the current command slot field
    this.command = this.command & ~(0x1F << 8) | slot << 8;

    if(fis[0] !== FIS_TYPE_REG_H2D || !(fis[1] & 0x80))
    {
        // Not a command: a device control update, such as a software reset
        this.finish(slot, header_addr, 0, 0);
        return;
    }

    const command = fis[2];
    const is_ext = command === ATA_CMD_READ_DMA_EXT || command === ATA_CMD_WRITE_DMA_EXT ||
        command === ATA_CMD_READ_SECTORS_EXT || command === ATA_CMD_WRITE_SECTORS_EXT;
    const lba = is_ext ?
        fis[4] + fis[5] * 0x100 + fis[6] * 0x10000 + fis[8] * 0x1000000 + fis[9] * 0x100000000 :
        fis[4] | fis[5] << 8 | fis[6] << 16 | (fis[7] & 0xF) << 24;
    const count = is_ext ? (fis[12] | fis[13] << 8) || 0x10000 : fis[12] || 0x100;

    dbg_log("ahci" + this.index + ": command " + h(command, 2) + " lba=" + h(lba) + " count=" + h(count), LOG_DISK);

    if(!this.disk)
    {
        this.finish(slot, header_addr, 0, ATA_ER_ABRT);
        return;
    }

    switch(command)
    {
        case ATA_CMD_IDENTIFY:
        {
            const length = this.write_to_prdt(table_addr, prdt_length, this.identify());
            this.send_pio_setup_fis(length);
            this.finish(slot, header_addr, length, 0);
            break;
        }

        case ATA_CMD_READ_DMA:
        case ATA_CMD_READ_DMA_EXT:
        case ATA_CMD_READ_SECTORS:
        case ATA_CMD_READ_SECTORS_EXT:
        case ATA_CMD_WRITE_DMA:
        case ATA_CMD_WRITE_DMA_EXT:
        case ATA_CMD_WRITE_SECTORS:
        case ATA_CMD_WRITE_SECTORS_EXT:
        {
            const is_write = command === ATA_CMD_WRITE_DMA || command === ATA_CMD_WRITE_DMA_EXT ||
                command === ATA_CMD_WRITE_SECTORS || command === ATA_CMD_WRITE_SECTORS_EXT;
            const regions = this.prdt_entries(table_addr, prdt_length);
            const byte_count = count * SECTOR_SIZE;

            if(lba + count > this.sector_count)
            {
                this.finish(slot, header_addr, 0, ATA_ER_IDNF);
            }
            else if(regions.reduce((sum, region) => sum + region.length, 0) < byte_count)
            {
                // The guest names less memory than the command transfers
                this.finish(slot, header_addr, 0, ATA_ER_ABRT);
            }
            else
            {
                this.transfer(slot, header_addr, regions, lba * SECTOR_SIZE, byte_count, is_write);
            }
            break;
        }

        case ATA_CMD_FLUSH_CACHE:
        case ATA_CMD_FLUSH_CACHE_EXT:
        case ATA_CMD_SET_FEATURES:
        case ATA_CMD_READ_VERIFY:
        case ATA_CMD_READ_VERIFY_EXT:
        case ATA_CMD_STANDBY_IMMEDIATE:
        case ATA_CMD_IDLE_IMMEDIATE:
        case ATA_CMD_CHECK_POWER_MODE:
        case ATA_CMD_INIT_DEVICE_PARAMETERS:
        case ATA_CMD_RECALIBRATE:
            this.finish(slot, header_addr, 0, 0);
            break;

        default:
            dbg_log("ahci" + this.index + ": unimplemented command " + h(command, 2), LOG_DISK);
            this.finish(slot, header_addr, 0, ATA_ER_ABRT);
    }
};

/**
 * Move the data of a read or write between the disk and the regions of guest memory that the
 * command names, in pieces: a host that pages guest memory or stores the disk takes only so
 * much at once.
 */
AHCIPort.prototype.transfer = function(slot, header_addr, regions, disk_offset, byte_count, is_write)
{
    const cancelled = this.commands_cancelled;
    let done = 0;
    let region = 0;
    let region_offset = 0;

    // Call f(addr, count) for the next `count` bytes of guest memory
    const for_each_region = (count, f) =>
    {
        while(count > 0)
        {
            const piece = Math.min(count, regions[region].length - region_offset);
            f(regions[region].addr + region_offset, piece);
            count -= piece;
            region_offset += piece;
            if(region_offset === regions[region].length)
            {
                region++;
                region_offset = 0;
            }
        }
    };

    const next = () =>
    {
        if(cancelled !== this.commands_cancelled)
        {
            return;
        }
        if(done === byte_count)
        {
            this.running = false;
            this.finish(slot, header_addr, byte_count, 0);
            return;
        }

        const count = Math.min(TRANSFER_PIECE_SIZE, byte_count - done);
        const offset = disk_offset + done;
        done += count;

        if(is_write)
        {
            const data = new Uint8Array(count);
            let at = 0;
            for_each_region(count, (addr, piece) =>
            {
                data.set(this.cpu.read_blob(addr, piece), at);
                at += piece;
            });
            this.disk.set(offset, data, next);
        }
        else
        {
            this.disk.get(offset, count, data =>
            {
                if(cancelled !== this.commands_cancelled)
                {
                    return;
                }
                let at = 0;
                for_each_region(count, (addr, piece) =>
                {
                    this.cpu.write_blob(data.subarray(at, at + piece), addr);
                    at += piece;
                });
                next();
            });
        }
    };

    this.running = true;
    next();
};

/**
 * Complete the command in a slot: byte count into the command header, a register FIS with the
 * status, and the interrupt.
 */
AHCIPort.prototype.finish = function(slot, header_addr, byte_count, error)
{
    this.cpu.write32(header_addr + 4, byte_count);

    this.task_file = error ? ATA_SR_DRDY | ATA_SR_ERR | error << 8 : ATA_SR_DRDY | ATA_SR_DSC;
    this.command_issue &= ~(1 << slot);
    this.send_d2h_fis(this.task_file & 0xFF, error);
    if(error)
    {
        this.interrupt_status |= IS_TFES;
    }
    this.controller.update_irq();

    this.run_next_command();
};

AHCIPort.prototype.send_d2h_fis = function(status, error)
{
    if(this.command & CMD_FRE)
    {
        const fis = new Uint8Array(20);
        fis[0] = FIS_TYPE_REG_D2H;
        fis[1] = 1 << 6; // interrupt
        fis[2] = status;
        fis[3] = error;
        fis[12] = 1;
        this.cpu.write_blob(fis, this.fis_base + RFIS_D2H);
    }
    this.interrupt_status |= IS_DHRS;
    this.controller.update_irq();
};

AHCIPort.prototype.send_pio_setup_fis = function(length)
{
    if(this.command & CMD_FRE)
    {
        const fis = new Uint8Array(20);
        fis[0] = FIS_TYPE_PIO_SETUP;
        fis[1] = 1 << 6 | 1 << 5; // interrupt, device to host
        fis[2] = ATA_SR_DRDY | ATA_SR_DSC | 0x08; // data request
        fis[15] = ATA_SR_DRDY | ATA_SR_DSC;
        fis[16] = length & 0xFF;
        fis[17] = length >> 8;
        this.cpu.write_blob(fis, this.fis_base + RFIS_PIO_SETUP);
    }
    this.interrupt_status |= IS_PSS;
};

/**
 * The guest memory of the commands that wait and of those that `issued` adds: the area for
 * what the port receives, the headers of the commands, their tables and the regions that
 * those name (see IO.register_write_copying). A command runs when the one before it is done.
 *
 * @param {function(number, number):boolean} need
 * @param {number} issued One bit per command slot
 */
AHCIPort.prototype.command_guest_memory = function(need, issued)
{
    need(this.fis_base, 0x100);
    for(let slots = this.command_issue | issued, slot = 0; slot < 32; slot++)
    {
        const header_addr = this.command_list_base + slot * 32;
        if(!(slots >>> slot & 1) || !need(header_addr, 32)) continue;

        const table_addr = this.cpu.read32s(header_addr + 8);
        const prdt_length = this.cpu.read32s(header_addr) >>> 16;
        if(!need(table_addr, 0x80 + prdt_length * 16)) continue;

        for(const { addr, length } of this.prdt_entries(table_addr, prdt_length))
        {
            need(addr, length);
        }
    }
};

/** Regions of guest memory that a command transfers data to or from */
AHCIPort.prototype.prdt_entries = function(table_addr, prdt_length)
{
    const entries = [];
    for(let i = 0; i < prdt_length; i++)
    {
        const entry_addr = table_addr + 0x80 + i * 16;
        entries.push({
            addr: this.cpu.read32s(entry_addr) >>> 0,
            length: (this.cpu.read32s(entry_addr + 12) & 0x3FFFFF) + 1,
        });
    }
    return entries;
};

/** @return {number} How many bytes went to guest memory */
AHCIPort.prototype.write_to_prdt = function(table_addr, prdt_length, data)
{
    let offset = 0;
    for(const { addr, length } of this.prdt_entries(table_addr, prdt_length))
    {
        const count = Math.min(length, data.length - offset);
        if(count <= 0)
        {
            break;
        }
        this.cpu.write_blob(data.subarray(offset, offset + count), addr);
        offset += count;
    }
    return offset;
};

AHCIPort.prototype.identify = function()
{
    const data = new Uint16Array(256);
    const set_string = (word, length, string) =>
    {
        string = string.padEnd(2 * length);
        for(let i = 0; i < length; i++)
        {
            data[word + i] = string.charCodeAt(2 * i) << 8 | string.charCodeAt(2 * i + 1);
        }
    };

    const cylinders = Math.min(16383, Math.floor(this.sector_count / (16 * 63)));
    const sectors28 = Math.min(this.sector_count, 0x0FFFFFFF);

    data[0] = 0x0040; // not removable
    data[1] = cylinders;
    data[3] = 16;
    data[6] = 63;
    set_string(10, 10, "STRATUM" + this.index);
    set_string(23, 4, "1.0");
    set_string(27, 20, "Stratum SATA Disk");
    data[47] = 0x8000;
    data[49] = 0x0300; // LBA, DMA
    data[50] = 0x4000;
    data[53] = 0x0006; // words 64-70 and 88 are valid
    data[60] = sectors28 & 0xFFFF;
    data[61] = sectors28 >>> 16;
    data[63] = 0x0007; // multiword DMA 0-2
    data[64] = 0x0003; // PIO 3-4
    data[76] = 0x0006; // SATA 1.5 and 3 Gbps, no NCQ
    data[80] = 0x01F0; // ATA-4 to ATA-8
    data[81] = 0x0029;
    data[82] = 0x4000; // NOP
    data[83] = 0x7400; // 48-bit addresses, flush cache, flush cache ext
    data[84] = 0x4000;
    data[85] = 0x4000;
    data[86] = 0x3400;
    data[87] = 0x4000;
    data[88] = 0x203F; // ultra DMA 0-5, 5 selected
    data[93] = 0;
    data[100] = this.sector_count & 0xFFFF;
    data[101] = this.sector_count >>> 16 & 0xFFFF;
    data[102] = Math.floor(this.sector_count / 0x100000000) & 0xFFFF;

    return new Uint8Array(data.buffer);
};

AHCIPort.prototype.get_state = function()
{
    return [
        this.command_list_base,
        this.fis_base,
        this.interrupt_status,
        this.interrupt_enable,
        this.command,
        this.sata_control,
        this.sata_error,
        this.sata_active,
        this.command_issue,
        this.task_file,
    ];
};

AHCIPort.prototype.set_state = function(state)
{
    this.command_list_base = state[0];
    this.fis_base = state[1];
    this.interrupt_status = state[2];
    this.interrupt_enable = state[3];
    this.command = state[4];
    this.sata_control = state[5];
    this.sata_error = state[6];
    this.sata_active = state[7];
    this.command_issue = state[8];
    this.task_file = state[9];
};
