// SPDX-License-Identifier: GPL-3.0-or-later

using LogiControl.Protocol;

namespace LogiControl.Client;

public static class IpcFrameStream
{
    public static async ValueTask WriteAsync(
        Stream stream,
        IpcFrameHeader header,
        ReadOnlyMemory<byte> payload,
        CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(stream);
        if (payload.Length != header.PayloadLength || payload.Length > IpcFrameCodec.MaximumPayloadLength)
        {
            throw new ArgumentException("The payload does not match the frame header.", nameof(payload));
        }

        var headerBytes = new byte[IpcFrameCodec.HeaderLength];
        if (!IpcFrameCodec.TryWriteHeader(headerBytes, header))
        {
            throw new InvalidDataException("The IPC frame header is invalid.");
        }

        await stream.WriteAsync(headerBytes, cancellationToken).ConfigureAwait(false);
        if (!payload.IsEmpty)
        {
            await stream.WriteAsync(payload, cancellationToken).ConfigureAwait(false);
        }

        await stream.FlushAsync(cancellationToken).ConfigureAwait(false);
    }

    public static async ValueTask<IpcFrame?> ReadAsync(
        Stream stream,
        CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(stream);
        var headerBytes = new byte[IpcFrameCodec.HeaderLength];
        int first = await stream.ReadAsync(headerBytes.AsMemory(0, 1), cancellationToken).ConfigureAwait(false);
        if (first == 0)
        {
            return null;
        }

        await ReadExactlyAsync(stream, headerBytes.AsMemory(1), cancellationToken).ConfigureAwait(false);
        if (!IpcFrameCodec.TryReadHeader(headerBytes, out IpcFrameHeader header))
        {
            throw new InvalidDataException("The IPC frame header is malformed.");
        }

        var payload = new byte[header.PayloadLength];
        await ReadExactlyAsync(stream, payload, cancellationToken).ConfigureAwait(false);
        return new IpcFrame(header, payload);
    }

    private static async ValueTask ReadExactlyAsync(
        Stream stream,
        Memory<byte> destination,
        CancellationToken cancellationToken)
    {
        int offset = 0;
        while (offset < destination.Length)
        {
            int read = await stream.ReadAsync(destination[offset..], cancellationToken).ConfigureAwait(false);
            if (read == 0)
            {
                throw new EndOfStreamException("The IPC frame ended before its declared length.");
            }

            offset += read;
        }
    }
}
