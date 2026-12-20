namespace WindowsAxon.Mesh.PeerToPeer.Consensus;

public enum RaftRole
{
    Follower,
    Candidate,
    Leader,
}

public enum RaftMessageType
{
    PreVote,
    PreVoteResponse,
    RequestVote,
    RequestVoteResponse,
    AppendEntries,
    AppendEntriesResponse,
}

public sealed record RaftLogEntry(long Index, long Term, string Kind, string Payload);

public sealed record RaftMessage(RaftMessageType Type,
                                 string From,
                                 string To,
                                 long Term,
                                 long PreviousIndex = 0,
                                 long PreviousTerm = 0,
                                 long LeaderCommit = 0,
                                 IReadOnlyList<RaftLogEntry>? Entries = null,
                                 bool Granted = false,
                                 long MatchIndex = 0,
                                 string? ReadContext = null);

public sealed record RaftDurableState(long Term,
                                      string? VotedFor,
                                      long CommitIndex,
                                      long SnapshotIndex,
                                      long SnapshotTerm,
                                      IReadOnlyList<RaftLogEntry> Entries);

public sealed record RaftEffect(RaftDurableState State,
                                IReadOnlyList<RaftMessage> Messages,
                                IReadOnlyList<RaftLogEntry> AppliedEntries,
                                IReadOnlyList<string> ReadyReads,
                                IReadOnlyList<string> SnapshotsToSend);

public sealed class RaftCore
{
    private readonly string _id;
    private readonly IReadOnlyList<string> _voters;
    private readonly int _electionTimeoutMs;
    private readonly int _heartbeatIntervalMs;
    private readonly List<RaftLogEntry> _log;
    private readonly Dictionary<string, long> _nextIndex = new(StringComparer.Ordinal);
    private readonly Dictionary<string, long> _matchIndex = new(StringComparer.Ordinal);
    private readonly Dictionary<string, long> _lastContact = new(StringComparer.Ordinal);
    private readonly HashSet<string> _votes = new(StringComparer.Ordinal);
    private readonly Dictionary<string, ReadBarrier> _reads = new(StringComparer.Ordinal);
    private readonly List<RaftMessage> _messages = [];
    private readonly List<RaftLogEntry> _applied = [];
    private readonly List<string> _readyReads = [];
    private readonly List<string> _snapshotsToSend = [];
    private long _term;
    private string? _votedFor;
    private long _commitIndex;
    private long _lastApplied;
    private long _snapshotIndex;
    private long _snapshotTerm;
    private long _lastLeaderContact;
    private long _lastElectionAttempt;
    private long _lastHeartbeatSent;
    private long _lastQuorumCheck;
    private bool _preVote;
    private long _termStartIndex;

    public RaftCore(string id,
                    IReadOnlyList<string> voters,
                    int electionTimeoutMs,
                    int heartbeatIntervalMs,
                    RaftDurableState? state = null)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(id);
        ArgumentNullException.ThrowIfNull(voters);

        if (voters.Count == 0 || !voters.Contains(id, StringComparer.Ordinal)
            || voters.Distinct(StringComparer.Ordinal).Count() != voters.Count)
        {
            throw new ArgumentException("Voters must be unique and include the local node.", nameof(voters));
        }

        if (heartbeatIntervalMs <= 0 || electionTimeoutMs <= heartbeatIntervalMs)
        {
            throw new ArgumentOutOfRangeException(nameof(electionTimeoutMs));
        }

        _id = id;
        _voters = voters.ToArray();
        _electionTimeoutMs = electionTimeoutMs;
        _heartbeatIntervalMs = heartbeatIntervalMs;
        _term = state?.Term ?? 0;
        _votedFor = state?.VotedFor;
        _commitIndex = state?.CommitIndex ?? 0;
        _snapshotIndex = state?.SnapshotIndex ?? 0;
        _snapshotTerm = state?.SnapshotTerm ?? 0;
        _log = state?.Entries.ToList() ?? [];
        _lastApplied = _snapshotIndex;
        ApplyCommitted();
    }

    public RaftRole Role { get; private set; }

    public string? LeaderId { get; private set; }

    public long Term => _term;

    public long CommitIndex => _commitIndex;

    public long LastApplied => _lastApplied;

    public long LastIndex => _snapshotIndex + _log.Count;

    public bool IsReady => Role == RaftRole.Leader && _commitIndex >= _termStartIndex;

    public long GetTermAt(long index) => TermAt(index);

    public RaftEffect Tick(long nowMs)
    {
        if (Role == RaftRole.Leader)
        {
            if (nowMs - _lastHeartbeatSent >= _heartbeatIntervalMs)
            {
                BroadcastAppend();
                _lastHeartbeatSent = nowMs;
            }

            if (nowMs - _lastQuorumCheck >= _electionTimeoutMs)
            {
                var active = 1 + _lastContact.Values.Count(time => nowMs - time < _electionTimeoutMs);

                if (active < Quorum)
                {
                    BecomeFollower(_term, null, nowMs);
                }

                _lastQuorumCheck = nowMs;
            }
        }
        else if (nowMs - Math.Max(_lastLeaderContact, _lastElectionAttempt) >= _electionTimeoutMs)
        {
            StartPreVote(nowMs);
        }

        return Drain();
    }

    public RaftEffect Step(RaftMessage message, long nowMs)
    {
        ArgumentNullException.ThrowIfNull(message);

        if (!string.Equals(message.To, _id, StringComparison.Ordinal)
            || !_voters.Contains(message.From, StringComparer.Ordinal))
        {
            return Drain();
        }

        if (message.Type is not (RaftMessageType.PreVote or RaftMessageType.PreVoteResponse)
            && message.Term > _term)
        {
            BecomeFollower(message.Term, null, nowMs);
        }

        switch (message.Type)
        {
            case RaftMessageType.PreVote:
                HandlePreVote(message, nowMs);
                break;
            case RaftMessageType.PreVoteResponse:
                HandleVoteResponse(message, nowMs, preVote: true);
                break;
            case RaftMessageType.RequestVote:
                HandleRequestVote(message, nowMs);
                break;
            case RaftMessageType.RequestVoteResponse:
                HandleVoteResponse(message, nowMs, preVote: false);
                break;
            case RaftMessageType.AppendEntries:
                HandleAppendEntries(message, nowMs);
                break;
            case RaftMessageType.AppendEntriesResponse:
                HandleAppendResponse(message, nowMs);
                break;
            default:
                throw new ArgumentOutOfRangeException(nameof(message));
        }

        return Drain();
    }

    public RaftEffect Propose(string kind, string payload)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(kind);
        ArgumentNullException.ThrowIfNull(payload);

        if (Role != RaftRole.Leader || _commitIndex < _termStartIndex)
        {
            throw new InvalidOperationException("No ready Raft leader is available.");
        }

        AppendLocal(kind, payload);
        BroadcastAppend();
        AdvanceCommit();

        return Drain();
    }

    public RaftEffect BeginRead(string context)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(context);

        if (Role != RaftRole.Leader || _commitIndex < _termStartIndex)
        {
            throw new InvalidOperationException("No ready Raft leader is available.");
        }

        var barrier = new ReadBarrier(_commitIndex);
        barrier.Acknowledged.Add(_id);
        _reads.Add(context, barrier);

        foreach (var voter in _voters)
        {
            if (voter != _id)
            {
                SendAppend(voter, context);
            }
        }

        CompleteReads();

        return Drain();
    }

    public RaftDurableState GetDurableState() =>
        new(_term, _votedFor, _commitIndex, _snapshotIndex, _snapshotTerm, _log.ToArray());

    public RaftEffect Compact(long appliedIndex)
    {
        if (appliedIndex <= _snapshotIndex || appliedIndex > _lastApplied)
        {
            throw new ArgumentOutOfRangeException(nameof(appliedIndex));
        }

        var term = TermAt(appliedIndex);
        _log.RemoveRange(0, checked((int)(appliedIndex - _snapshotIndex)));
        _snapshotIndex = appliedIndex;
        _snapshotTerm = term;

        return Drain();
    }

    public RaftEffect InstallSnapshot(string leaderId,
                                      long leaderTerm,
                                      long index,
                                      long term,
                                      long nowMs)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(leaderId);

        if (leaderTerm < _term || !_voters.Contains(leaderId, StringComparer.Ordinal))
        {
            return Drain();
        }

        BecomeFollower(leaderTerm, leaderId, nowMs);

        if (index <= _lastApplied)
        {
            return Drain();
        }

        if (TermAt(index) == term)
        {
            _log.RemoveRange(0, checked((int)(index - _snapshotIndex)));
        }
        else
        {
            _log.Clear();
        }

        _snapshotIndex = index;
        _snapshotTerm = term;
        _commitIndex = Math.Max(_commitIndex, index);
        _lastApplied = index;
        ApplyCommitted();

        return Drain();
    }

    public RaftEffect SnapshotAccepted(string voter, long index, long nowMs)
    {
        if (Role == RaftRole.Leader && _matchIndex.ContainsKey(voter))
        {
            _lastContact[voter] = nowMs;
            _matchIndex[voter] = Math.Max(_matchIndex[voter], index);
            _nextIndex[voter] = _matchIndex[voter] + 1;
            SendAppend(voter);
        }

        return Drain();
    }

    private int Quorum => _voters.Count / 2 + 1;

    private long TermAt(long index)
    {
        if (index == _snapshotIndex)
        {
            return _snapshotTerm;
        }

        if (index < _snapshotIndex || index > LastIndex)
        {
            return -1;
        }

        return _log[checked((int)(index - _snapshotIndex - 1))].Term;
    }

    private void StartPreVote(long nowMs)
    {
        _preVote = true;
        LeaderId = null;
        _votes.Clear();
        _votes.Add(_id);
        _lastElectionAttempt = nowMs;

        foreach (var voter in _voters)
        {
            if (voter != _id)
            {
                _messages.Add(new RaftMessage(RaftMessageType.PreVote,
                                              _id,
                                              voter,
                                              _term + 1,
                                              LastIndex,
                                              TermAt(LastIndex)));
            }
        }

        if (_votes.Count >= Quorum)
        {
            StartElection(nowMs);
        }
    }

    private void StartElection(long nowMs)
    {
        _preVote = false;
        _term++;
        _votedFor = _id;
        Role = RaftRole.Candidate;
        LeaderId = null;
        _votes.Clear();
        _votes.Add(_id);
        _lastElectionAttempt = nowMs;

        foreach (var voter in _voters)
        {
            if (voter != _id)
            {
                _messages.Add(new RaftMessage(RaftMessageType.RequestVote,
                                              _id,
                                              voter,
                                              _term,
                                              LastIndex,
                                              TermAt(LastIndex)));
            }
        }

        if (_votes.Count >= Quorum)
        {
            BecomeLeader(nowMs);
        }
    }

    private void BecomeFollower(long term, string? leader, long nowMs)
    {
        if (term > _term)
        {
            _term = term;
            _votedFor = null;
        }

        Role = RaftRole.Follower;
        LeaderId = leader;
        _preVote = false;
        _reads.Clear();
        if (leader is null)
        {
            _lastElectionAttempt = nowMs;
        }
        else
        {
            _lastLeaderContact = nowMs;
        }
    }

    private void BecomeLeader(long nowMs)
    {
        Role = RaftRole.Leader;
        LeaderId = _id;
        _lastHeartbeatSent = nowMs;
        _lastQuorumCheck = nowMs;
        _lastContact.Clear();
        _termStartIndex = LastIndex + 1;

        foreach (var voter in _voters)
        {
            if (voter != _id)
            {
                _nextIndex[voter] = LastIndex + 1;
                _matchIndex[voter] = 0;
            }
        }

        AppendLocal("noop", "");
        BroadcastAppend();
        AdvanceCommit();
    }

    private void HandlePreVote(RaftMessage message, long nowMs)
    {
        var canVote = Role != RaftRole.Leader
                      && message.Term >= _term + 1
                      && (LeaderId is null || nowMs - _lastLeaderContact >= _electionTimeoutMs)
                      && IsLogCurrent(message.PreviousIndex, message.PreviousTerm);
        _messages.Add(new RaftMessage(RaftMessageType.PreVoteResponse, _id, message.From, message.Term, Granted: canVote));
    }

    private void HandleRequestVote(RaftMessage message, long nowMs)
    {
        var canVote = message.Term == _term
                      && (_votedFor is null || _votedFor == message.From)
                      && IsLogCurrent(message.PreviousIndex, message.PreviousTerm);

        if (canVote)
        {
            _votedFor = message.From;
            _lastElectionAttempt = nowMs;
        }

        _messages.Add(new RaftMessage(RaftMessageType.RequestVoteResponse, _id, message.From, _term, Granted: canVote));
    }

    private void HandleVoteResponse(RaftMessage message, long nowMs, bool preVote)
    {
        if (preVote != _preVote || !message.Granted
            || (preVote ? message.Term != _term + 1 : message.Term != _term)
            || (!preVote && Role != RaftRole.Candidate))
        {
            return;
        }

        _votes.Add(message.From);

        if (_votes.Count >= Quorum)
        {
            if (preVote)
            {
                StartElection(nowMs);
            }
            else
            {
                BecomeLeader(nowMs);
            }
        }
    }

    private bool IsLogCurrent(long candidateIndex, long candidateTerm)
    {
        var lastTerm = TermAt(LastIndex);

        return candidateTerm > lastTerm || (candidateTerm == lastTerm && candidateIndex >= LastIndex);
    }

    private void HandleAppendEntries(RaftMessage message, long nowMs)
    {
        if (message.Term < _term)
        {
            _messages.Add(new RaftMessage(RaftMessageType.AppendEntriesResponse, _id, message.From, _term));

            return;
        }

        BecomeFollower(message.Term, message.From, nowMs);

        if (TermAt(message.PreviousIndex) != message.PreviousTerm)
        {
            _messages.Add(new RaftMessage(RaftMessageType.AppendEntriesResponse,
                                          _id,
                                          message.From,
                                          _term,
                                          MatchIndex: Math.Min(message.PreviousIndex - 1, LastIndex),
                                          ReadContext: message.ReadContext));

            return;
        }

        foreach (var entry in message.Entries ?? [])
        {
            if (entry.Index <= LastIndex && TermAt(entry.Index) != entry.Term)
            {
                if (entry.Index <= _commitIndex)
                {
                    throw new InvalidOperationException("A committed Raft entry cannot be replaced.");
                }

                _log.RemoveRange(checked((int)(entry.Index - _snapshotIndex - 1)),
                                 checked((int)(LastIndex - entry.Index + 1)));
            }

            if (entry.Index > LastIndex)
            {
                if (entry.Index != LastIndex + 1)
                {
                    throw new InvalidOperationException("Raft entries must be contiguous.");
                }

                _log.Add(entry);
            }
        }

        _commitIndex = Math.Max(_commitIndex, Math.Min(message.LeaderCommit, LastIndex));
        ApplyCommitted();
        _messages.Add(new RaftMessage(RaftMessageType.AppendEntriesResponse,
                                      _id,
                                      message.From,
                                      _term,
                                      Granted: true,
                                      MatchIndex: LastIndex,
                                      ReadContext: message.ReadContext));
    }

    private void HandleAppendResponse(RaftMessage message, long nowMs)
    {
        if (Role != RaftRole.Leader || message.Term != _term)
        {
            return;
        }

        _lastContact[message.From] = nowMs;

        if (message.ReadContext is not null && _reads.TryGetValue(message.ReadContext, out var barrier))
        {
            barrier.Acknowledged.Add(message.From);
            CompleteReads();
        }

        if (!message.Granted)
        {
            _nextIndex[message.From] = Math.Max(1,
                                                Math.Min(_nextIndex[message.From] - 1, message.MatchIndex + 1));
            SendAppend(message.From);

            return;
        }

        _matchIndex[message.From] = Math.Max(_matchIndex[message.From], message.MatchIndex);
        _nextIndex[message.From] = _matchIndex[message.From] + 1;
        AdvanceCommit();

        if (_nextIndex[message.From] <= LastIndex)
        {
            SendAppend(message.From);
        }
    }

    private void AdvanceCommit()
    {
        for (var index = LastIndex; index > _commitIndex; index--)
        {
            if (TermAt(index) != _term)
            {
                continue;
            }

            var replicated = 1 + _matchIndex.Values.Count(match => match >= index);

            if (replicated >= Quorum)
            {
                _commitIndex = index;
                ApplyCommitted();
                BroadcastAppend();

                return;
            }
        }
    }

    private void ApplyCommitted()
    {
        while (_lastApplied < _commitIndex)
        {
            _lastApplied++;
            _applied.Add(_log[checked((int)(_lastApplied - _snapshotIndex - 1))]);
        }

        CompleteReads();
    }

    private void CompleteReads()
    {
        foreach (var (context, barrier) in _reads.ToArray())
        {
            if (barrier.Acknowledged.Count >= Quorum && _lastApplied >= barrier.CommitIndex)
            {
                _readyReads.Add(context);
                _reads.Remove(context);
            }
        }
    }

    private void AppendLocal(string kind, string payload) =>
        _log.Add(new RaftLogEntry(LastIndex + 1, _term, kind, payload));

    private void BroadcastAppend()
    {
        foreach (var voter in _voters)
        {
            if (voter != _id)
            {
                SendAppend(voter);
            }
        }
    }

    private void SendAppend(string voter, string? readContext = null)
    {
        if (_nextIndex[voter] <= _snapshotIndex)
        {
            _snapshotsToSend.Add(voter);

            return;
        }

        var previous = _nextIndex[voter] - 1;
        var entries = _log.Where(entry => entry.Index > previous).Take(8).ToArray();
        _messages.Add(new RaftMessage(RaftMessageType.AppendEntries,
                                      _id,
                                      voter,
                                      _term,
                                      previous,
                                      TermAt(previous),
                                      _commitIndex,
                                      entries,
                                      ReadContext: readContext));
    }

    private RaftEffect Drain()
    {
        var effect = new RaftEffect(GetDurableState(),
                                    _messages.ToArray(),
                                    _applied.ToArray(),
                                    _readyReads.ToArray(),
                                    _snapshotsToSend.ToArray());
        _messages.Clear();
        _applied.Clear();
        _readyReads.Clear();
        _snapshotsToSend.Clear();

        return effect;
    }

    private sealed class ReadBarrier(long commitIndex)
    {
        public long CommitIndex { get; } = commitIndex;

        public HashSet<string> Acknowledged { get; } = new(StringComparer.Ordinal);
    }
}
