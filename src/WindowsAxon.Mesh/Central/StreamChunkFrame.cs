using System.Buffers.Binary;

namespace WindowsAxon.Mesh.Central;

/// <summary>Binary stream chunk: 16-byte stream id, 8-byte little-endian sequence, then raw data.</summary>
public static class StreamChunkFrame
{
    public const int HeaderBytes = 24;

    public static byte[] Encode(string streamId, long sequence, ReadOnlySpan<byte> data)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(streamId);

        if (!Guid.TryParseExact(streamId, "N", out var id))
        {
            throw new ArgumentException($"Stream id '{streamId}' is not a 32-digit GUID.", nameof(streamId));
        }

        var frame = new byte[HeaderBytes + data.Length];
        id.TryWriteBytes(frame.AsSpan(0, 16));
        BinaryPrimitives.WriteInt64LittleEndian(frame.AsSpan(16, 8), sequence);
        data.CopyTo(frame.AsSpan(HeaderBytes));

        return frame;
    }

    public static bool TryReadStreamId(ReadOnlySpan<byte> frame, out string streamId)
    {
        if (frame.Length < HeaderBytes)
        {
            streamId = "";

            return false;
        }

        streamId = new Guid(frame[..16]).ToString("N");

        return true;
    }

    public static bool TryDecode(byte[] frame, out string streamId, out long sequence, out ReadOnlyMemory<byte> data)
    {
        ArgumentNullException.ThrowIfNull(frame);

        if (!TryReadStreamId(frame, out streamId))
        {
            sequence = 0;
            data = default;

            return false;
        }

        sequence = BinaryPrimitives.ReadInt64LittleEndian(frame.AsSpan(16, 8));
        data = frame.AsMemory(HeaderBytes);

        return true;
    }
}
