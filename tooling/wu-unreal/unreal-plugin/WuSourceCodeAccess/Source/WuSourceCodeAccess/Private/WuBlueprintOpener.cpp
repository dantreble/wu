#include "WuBlueprintOpener.h"

#include "Containers/Ticker.h"
#include "Editor.h"
#include "Engine/World.h"
#include "Framework/Application/SlateApplication.h"
#include "Framework/Docking/TabManager.h"
#include "Framework/Notifications/NotificationManager.h"
#include "HAL/FileManager.h"
#include "HAL/PlatformProcess.h"
#include "Kismet2/KismetEditorUtilities.h"
#include "Misc/EngineVersionComparison.h"
#include "Misc/FileHelper.h"
#include "Misc/Paths.h"
#include "Subsystems/AssetEditorSubsystem.h"
#include "UObject/UObjectGlobals.h"
#include "Widgets/Notifications/SNotificationList.h"
#include "Widgets/SWindow.h"

#define LOCTEXT_NAMESPACE "WuBlueprintOpener"

#if UE_VERSION_OLDER_THAN(5, 0, 0)
using FWuTicker = FTicker;
#else
using FWuTicker = FTSTicker;
#endif

void FWuBlueprintOpener::Startup()
{
	if (IsRunningCommandlet())
	{
		return;
	}
	FFileHelper::SaveStringToFile(FString::FromInt(FPlatformProcess::GetCurrentProcessId()), *ProcessIdFile());
	Ticker = FWuTicker::GetCoreTicker().AddTicker(FTickerDelegate::CreateRaw(this, &FWuBlueprintOpener::Tick), 0.25f);
	bStarted = true;
}

void FWuBlueprintOpener::Shutdown()
{
	// The ticker can't tell: Unreal clears its tickers before it unloads plugins.
	if (!bStarted)
	{
		return;
	}
	bStarted = false;
#if UE_VERSION_OLDER_THAN(5, 0, 0)
	FWuTicker::GetCoreTicker().RemoveTicker(Ticker);
#else
	FWuTicker::RemoveTicker(Ticker);
#endif
	IFileManager::Get().Delete(*ProcessIdFile());
}

FString FWuBlueprintOpener::Directory()
{
	return FPaths::ConvertRelativePathToFull(FPaths::Combine(FPaths::ProjectSavedDir(), TEXT("Wu")));
}

FString FWuBlueprintOpener::ProcessIdFile()
{
	return FPaths::Combine(Directory(), TEXT("editor.pid"));
}

bool FWuBlueprintOpener::Tick(float DeltaTime)
{
	// Requests wait while the editor is starting, or while a dialog is open.
	if (!GEditor || !FSlateApplication::IsInitialized()
		|| FSlateApplication::Get().GetActiveModalWindow().IsValid())
	{
		return true;
	}

	const FString Requests = FPaths::Combine(Directory(), TEXT("Open"));
	TArray<FString> Names;
	IFileManager::Get().FindFiles(Names, *Requests, TEXT(".request"));
	Names.Sort();
	for (const FString& Name : Names)
	{
		const FString Path = FPaths::Combine(Requests, Name);
		TArray<FString> Lines;
		const bool bRead = FFileHelper::LoadFileToStringArray(Lines, *Path);
		// Opening an asset can tick the editor, which must not find the request again.
		if (!IFileManager::Get().Delete(*Path) || !bRead || Lines.Num() == 0)
		{
			continue;
		}
		Open(Lines[0], Lines.Num() > 1 ? Lines[1] : FString());
	}
	return true;
}

void FWuBlueprintOpener::Open(const FString& AssetPath, const FString& NodePath)
{
	UObject* Asset = LoadObject<UObject>(nullptr, *AssetPath);
	if (!Asset)
	{
		FNotificationInfo Info(FText::Format(LOCTEXT("NotFound", "Wu asked for {0}, which could not be loaded."), FText::FromString(AssetPath)));
		Info.ExpireDuration = 6.0f;
		FSlateNotificationManager::Get().AddNotification(Info);
		return;
	}

	UAssetEditorSubsystem* AssetEditors = GEditor->GetEditorSubsystem<UAssetEditorSubsystem>();
	const bool bIsLevel = Asset->IsA<UWorld>();
	if (bIsLevel && Asset != GEditor->GetEditorWorldContext().World())
	{
		// Its graph nodes can only be shown once the level is open.
		AssetEditors->OpenEditorForAsset(Asset);
	}

	const UObject* Node = NodePath.IsEmpty() ? nullptr : FindObject<UObject>(nullptr, *NodePath);
	if (Node)
	{
		FKismetEditorUtilities::BringKismetToFocusAttentionOnObject(Node);
	}
	else if (!bIsLevel)
	{
		AssetEditors->OpenEditorForAsset(Asset);
	}

	TSharedPtr<SWindow> Window = FSlateApplication::Get().GetActiveTopLevelRegularWindow();
	if (!Window.IsValid())
	{
		Window = FGlobalTabmanager::Get()->GetRootWindow();
	}
	if (Window.IsValid())
	{
		Window->HACK_ForceToFront();
	}
}

#undef LOCTEXT_NAMESPACE
