---
name: windows-kb-lookup
description: Search Microsoft KB articles by keywords or KB number, read them, and use their known issues, causes, and workarounds to debug a Windows problem. Use for a problem that started after an update, an error code or HRESULT, a KB number, or a request to find the Microsoft KB for a symptom.
metadata:
  tools: "system_get_info windows_update_history web_read web_search"
---
# When to use
The user has a Windows problem and a Microsoft KB article can explain it. Examples: a feature broke after an update, an update failed with an error code, or the user names a KB number.

# Background
Microsoft KB articles are on support.microsoft.com. An update KB article has sections such as "Improvements", "Known issues in this update", "Symptoms", "Workaround", "How to get this update", and "File information". A troubleshooting KB article has sections such as "Symptoms", "Cause", "Resolution", and "More information".
The search page https://support.microsoft.com/en-us/search/results?query=<keywords> searches only Microsoft support content. web_read can read it and each KB article. https://support.microsoft.com/help/<number> opens the KB article for a KB number.
An update KB applies only to the Windows version and OS build ranges in its title, for example "OS Builds 22621.4249 and 22631.4249".

# Steps
1. Run system_get_info to get the Windows version and OS build.
2. If the problem started after an update, run windows_update_history {"count": 30}. Find KB numbers installed near the start of the problem, and failed entries with their HResult.
3. Make search keywords: the symptom in short words, the error code or HResult, the product area (for example printer, Bluetooth, Remote Desktop), and the KB number when known. Do not put personal data, file paths, or user names in the keywords.
4. Search with web_read on https://support.microsoft.com/en-us/search/results?query=<URL-encoded keywords>. If it has no relevant results, run web_search with "site:support.microsoft.com <keywords>". For a known KB number, skip the search and read https://support.microsoft.com/help/<number>.
5. Pick at most 3 results whose title matches the symptom and this Windows version. Read each one with web_read.
6. From each article, take only: the KB number, the title, the OS builds it applies to, the matching known issue or symptom text, the cause, and the workaround or resolution. Quote the exact sentences for the symptom and the workaround.
7. Compare the article with this computer: the OS build from step 1 and the installed KBs from step 2. Say whether the article applies, does not apply, or cannot be confirmed, and why.
8. Tell the user the matching KB number and link, the cause, and the official workaround as steps. If no article matches, say so and list the keywords you searched.

# Rules
- Use only text that web_read returned. If a page did not load or a section is missing, say that you could not read it. Do not fill it in from memory.
- This skill only finds and explains. To apply a workaround, use the tools for that task, and ask the user first for any change.
- Removing an update lowers security. Do not remove an update unless the user asks, and say which security fixes the update contains first.

# Example
User: my network printer stopped printing after yesterday's windows update
Step: {"thought":"Get the OS build, then find the updates installed yesterday","action":"system_get_info","args":{}}
Step: {"thought":"Find KB numbers installed near the start of the problem","action":"windows_update_history","args":{"count":30}}
Step: {"thought":"Search Microsoft support for the symptom and the new KB","action":"web_read","args":{"url":"https://support.microsoft.com/en-us/search/results?query=network%20printer%20stopped%20printing%20KB5043145"}}
