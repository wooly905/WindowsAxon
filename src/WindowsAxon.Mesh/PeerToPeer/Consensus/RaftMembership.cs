using System.Security.Cryptography;
using System.Text;

namespace WindowsAxon.Mesh.PeerToPeer.Consensus;

public static class RaftMembership
{
    public static string Hash(IReadOnlyList<string> voters) =>
        Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(
            string.Join('\n', voters.Order(StringComparer.Ordinal)))));
}
