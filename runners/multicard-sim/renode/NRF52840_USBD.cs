//
// USBD, NVMC and board model of an nRF52840 dongle for Renode, as far as the firmware
// uses them. The host side is the Unix socket protocol of ../src/usb.rs.
//
using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Net.Sockets;
using System.Threading;
using Antmicro.Renode.Core;
using Antmicro.Renode.Peripherals.Bus;
using Antmicro.Renode.Peripherals.GPIOPort;
using Antmicro.Renode.Peripherals.Timers;
using Antmicro.Renode.Time;

namespace Antmicro.Renode.Peripherals.USB
{
    public class NRF52840_NVMC : IDoubleWordPeripheral, IKnownSize
    {
        public NRF52840_NVMC(IMachine machine) { this.machine = machine; }
        public void Reset() { }
        public uint ReadDoubleWord(long offset) => offset == 0x400 || offset == 0x408 ? 1u : 0u;
        public void WriteDoubleWord(long offset, uint value)
        {
            if(offset == 0x508)
            {
                machine.SystemBus.WriteBytes(Enumerable.Repeat((byte)0xFF, 4096).ToArray(), value);
            }
        }
        public long Size => 0x1000;
        private readonly IMachine machine;
    }

    public class NRF52840_USBD : IDoubleWordPeripheral, IKnownSize
    {
        public NRF52840_USBD(IMachine machine)
        {
            this.machine = machine;
            IRQ = new GPIO();
            for(var i = 0; i < 8; i++)
            {
                endpoints[i] = new Endpoint();
            }
            frameTimer = new LimitTimer(machine.ClockSource, 1000, this, "sof", 1, Direction.Ascending, true, WorkMode.Periodic, true, true);
            frameTimer.LimitReached += OnFrame;
        }

        public void Reset() { }

        // Starts the USB host once the firmware enables the pull-up.
        public void Listen(string socketPath, bool pressButton)
        {
            this.socketPath = socketPath;
            this.pressButton = pressButton;
            Button(false);
        }

        public uint ReadDoubleWord(long offset)
        {
            lock(sync)
            {
                if(offset >= 0x100 && offset < 0x164)
                {
                    return events[(offset - 0x100) / 4] ? 1u : 0u;
                }
                if(offset >= 0x480 && offset < 0x4A0)
                {
                    return setup[(offset - 0x480) / 4];
                }
                if(offset >= 0x4A0 && offset < 0x4C0)
                {
                    return (uint)(endpoints[(offset - 0x4A0) / 4].Out?.Length ?? 0);
                }
                switch(offset)
                {
                case 0x200: return shorts;
                case 0x400: return Get(0x500) != 0 ? 0x800u : 0; // EVENTCAUSE.READY
                case 0x46C: return dataStatus;
                case 0x520: return frame & 0x7FF;
                default: return Get(offset);
                }
            }
        }

        public void WriteDoubleWord(long offset, uint value)
        {
            lock(sync)
            {
                if(offset >= 0x04 && offset < 0x24 && value != 0)
                {
                    var i = (offset - 0x04) / 4;
                    var length = (int)Get(0x604 + 0x14 * i);
                    endpoints[i].In = length == 0 ? new byte[0] : machine.SystemBus.ReadBytes(Get(0x600 + 0x14 * i), length);
                    events[2 + i] = true; // ENDEPIN
                }
                else if(offset >= 0x28 && offset < 0x48 && value != 0)
                {
                    var i = (offset - 0x28) / 4;
                    var data = endpoints[i].Out ?? new byte[0];
                    if(data.Length > 0)
                    {
                        machine.SystemBus.WriteBytes(data, Get(0x700 + 0x14 * i));
                    }
                    events[12 + i] = true; // ENDEPOUT
                }
                else if(offset >= 0x100 && offset < 0x164)
                {
                    events[(offset - 0x100) / 4] = value != 0;
                }
                else if(offset >= 0x4A0 && offset < 0x4C0)
                {
                    endpoints[(offset - 0x4A0) / 4].Out = null;
                    endpoints[(offset - 0x4A0) / 4].Ready = true;
                }
                else
                {
                    switch(offset)
                    {
                    case 0x50: statusStage = true; break;
                    case 0x54: stalled = value != 0; break;
                    case 0x200: shorts = value; break;
                    case 0x304: interrupts |= value; break;
                    case 0x308: interrupts &= ~value; break;
                    case 0x468: break; // EPSTATUS, captured buffers are free at once
                    case 0x46C: dataStatus &= ~value; break;
                    case 0x504:
                        if(value != 0 && host == null && socketPath != null)
                        {
                            host = new Thread(RunHost) { IsBackground = true };
                            host.Start();
                        }
                        break;
                    default: registers[offset] = value; break;
                    }
                }
                Update();
                Monitor.PulseAll(sync);
            }
        }

        public GPIO IRQ { get; }
        public long Size => 0x1000;

        private uint Get(long offset) => registers.TryGetValue(offset, out var value) ? value : 0;

        private void Update()
        {
            var active = false;
            for(var i = 0; i < events.Length; i++)
            {
                active |= events[i] && (interrupts & (1u << i)) != 0;
            }
            IRQ.Set(active);
        }

        // Called once per millisecond of virtual time.
        private void OnFrame()
        {
            lock(sync)
            {
                frame++;
                events[21] = true;
                Update();
                Monitor.PulseAll(sync);
            }
            if(!configured)
            {
                return;
            }
            var waiting = !((NRF52840_GPIO)machine["sysbus.gpio0"]).Connections[6].IsSet;
            if(waiting && waitingFrames++ == 0)
            {
                Console.Error.WriteLine("touch requested");
            }
            if(!waiting)
            {
                waitingFrames = 0;
            }
            var phase = waitingFrames % 400;
            Button(pressButton && phase > 200);
        }

        private void Button(bool pressed)
        {
            if(pressed != buttonPressed)
            {
                buttonPressed = pressed;
                ((NRF52840_GPIO)machine["sysbus.gpio1"]).OnGPIO(6, !pressed);
            }
        }

        // Waits until `step` returns true; a deadline of null waits forever.
        private bool WaitFor(DateTime? deadline, Func<bool> step)
        {
            lock(sync)
            {
                while(!step())
                {
                    var left = deadline == null ? 1000 : (deadline.Value - DateTime.UtcNow).TotalMilliseconds;
                    if(left <= 0)
                    {
                        return false;
                    }
                    Monitor.Wait(sync, (int)Math.Ceiling(left));
                }
                return true;
            }
        }

        private int HostOut(int i, byte[] packet, DateTime? deadline)
        {
            return WaitFor(deadline, () =>
            {
                if(!endpoints[i].Ready)
                {
                    return false;
                }
                endpoints[i].Ready = false;
                endpoints[i].Out = packet;
                dataStatus |= 1u << (16 + i);
                events[24] = true;
                return true;
            }) ? 0 : ErrorTimeout;
        }

        private int HostIn(int i, int length, DateTime? deadline, List<byte> data)
        {
            while(true)
            {
                byte[] packet = null;
                var stall = false;
                if(!WaitFor(deadline, () =>
                {
                    stall = i == 0 && stalled;
                    packet = endpoints[i].In;
                    if(stall || packet == null)
                    {
                        return stall;
                    }
                    endpoints[i].In = null;
                    if(i == 0)
                    {
                        events[10] = true; // EP0DATADONE
                        statusStage |= (shorts & 2) != 0;
                    }
                    else
                    {
                        dataStatus |= 1u << i;
                        events[24] = true;
                    }
                    return true;
                }))
                {
                    return ErrorTimeout;
                }
                if(stall)
                {
                    return ErrorPipe;
                }
                data.AddRange(packet);
                if(packet.Length < 64 || data.Count >= length)
                {
                    return 0;
                }
            }
        }

        // Control transfer without an OUT data stage.
        private int HostControl(byte[] packet, DateTime? deadline, List<byte> data)
        {
            lock(sync)
            {
                Array.Copy(packet, setup, 8);
                stalled = false;
                statusStage = false;
                endpoints[0].In = null;
                events[23] = true; // EP0SETUP
            }
            if((packet[0] & 0x80) != 0)
            {
                return HostIn(0, packet[6] | packet[7] << 8, deadline, data);
            }
            var stall = false;
            return !WaitFor(deadline, () => (stall = stalled) || statusStage) ? ErrorTimeout : stall ? ErrorPipe : 0;
        }

        private void RunHost()
        {
            Thread.Sleep(100);
            lock(sync)
            {
                events[0] = true; // USBRESET
            }
            Thread.Sleep(100);
            while(HostControl(new byte[] { 0, 9, 1, 0, 0, 0, 0, 0 }, DateTime.UtcNow.AddSeconds(5), new List<byte>()) != 0)
            {
            }
            configured = true;
            var listener = new Socket(AddressFamily.Unix, SocketType.Stream, ProtocolType.Unspecified);
            listener.Bind(new UnixDomainSocketEndPoint(socketPath));
            listener.Listen(8);
            while(true)
            {
                var connection = new NetworkStream(listener.Accept(), true);
                new Thread(() => Serve(connection)) { IsBackground = true }.Start();
            }
        }

        private void Serve(Stream stream)
        {
            try
            {
                while(true)
                {
                    var header = ReadExactly(stream, 10);
                    var timeout = BitConverter.ToUInt32(header, 2);
                    var length = BitConverter.ToInt32(header, 6);
                    DateTime? deadline = timeout == 0 ? (DateTime?)null : DateTime.UtcNow.AddMilliseconds(timeout);
                    var data = new List<byte>();
                    var status = 0;
                    var endpoint = header[1] & 7;
                    switch(header[0])
                    {
                    case 0:
                        status = HostControl(ReadExactly(stream, length), deadline, data);
                        break;
                    case 1:
                        var output = ReadExactly(stream, length);
                        for(var i = 0; i < length && status == 0; i += 64)
                        {
                            status = HostOut(endpoint, output.Skip(i).Take(64).ToArray(), deadline);
                        }
                        break;
                    default:
                        status = HostIn(endpoint, length, deadline, data);
                        break;
                    }
                    var reply = BitConverter.GetBytes(status).Concat(BitConverter.GetBytes(data.Count)).Concat(data).ToArray();
                    stream.Write(reply, 0, reply.Length);
                }
            }
            catch(IOException)
            {
                // the host closed the connection
            }
        }

        private static byte[] ReadExactly(Stream stream, int length)
        {
            var buffer = new byte[length];
            for(var i = 0; i < length;)
            {
                var n = stream.Read(buffer, i, length - i);
                if(n == 0)
                {
                    throw new IOException();
                }
                i += n;
            }
            return buffer;
        }

        private class Endpoint
        {
            public byte[] In;
            public byte[] Out;
            public bool Ready;
        }

        private const int ErrorTimeout = -7;
        private const int ErrorPipe = -9;

        private readonly IMachine machine;
        private readonly LimitTimer frameTimer;
        private readonly object sync = new object();
        private readonly Endpoint[] endpoints = new Endpoint[8];
        private readonly Dictionary<long, uint> registers = new Dictionary<long, uint>();
        private readonly bool[] events = new bool[25];
        private readonly byte[] setup = new byte[8];
        private uint dataStatus;
        private uint interrupts;
        private uint shorts;
        private uint frame;
        private bool stalled;
        private bool statusStage;
        private volatile bool configured;
        private Thread host;
        private string socketPath;
        private bool pressButton;
        private bool buttonPressed = true;
        private int waitingFrames;
    }
}
